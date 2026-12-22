//! HTTP routing: API paths are
//! matched case-insensitively without leading or trailing slashes, a wrong method gets
//! 405, then `--web-dir` files, embedded assets, the `/` and `/kvm` redirect to the viewer,
//! and 404. Before all that, a `Host` that is neither an IP address nor one of the Pi's own
//! names (`localhost`, its host name, `<host name>.local`, `--allow-host`) gets 421, against
//! DNS rebinding; with `--https-redirect` every plain HTTP request gets a 307 to the HTTPS
//! port; a request other than GET or HEAD whose `Origin` is not the `Host` gets 403. Once a
//! password is set (see [`crate::auth`]) the API needs a session cookie or HTTP Basic (401
//! otherwise, with a Basic challenge except to the web UI); the web UI's files, `/kvm/login`
//! and `/kvm/logout` do not, so the lock screen can show. A client of the Pi's setup network
//! (`--setup-ap`, connected to 10.42.0.1) gets only the Wi-Fi setup: the web UI's files,
//! `/kvm/info`, `/kvm/wifi`, `/kvm/wifi/scan`, `/kvm/wifi/add` and the lock screen's calls
//! (403 for other calls), with the password once one is set; any other address or host name
//! redirects to the setup page, so phones show it as a captive portal. Every response
//! forbids framing (`X-Frame-Options`, `frame-ancestors`) and content sniffing.

pub mod kvm;
pub mod server;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use bytes::Bytes;
use http::{HeaderValue, Method, StatusCode, header};
use http_body_util::BodyExt;
use serde::Serialize;

use crate::api_types::to_json_bytes;
use crate::app::App;
use crate::assets::{self, Asset};
use crate::auth::Grant;
use crate::logger;

/// Per-connection facts, put in the request extensions by the server.
#[derive(Clone, Copy, Debug)]
pub struct ConnInfo {
    pub tls: bool,
    pub remote: Option<SocketAddr>,
    /// The Pi's address the client connected to (10.42.0.1 on the setup network).
    pub local: Option<SocketAddr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endpoint {
    ScreenMjpeg,
    ScreenWebRtc,
    Keyboard,
    KeyboardLeds,
    Pointer,
    Events,
    UsbState,
    UsbAttach,
    UsbDetach,
    Info,
    AgentsPause,
    Password,
    Login,
    Logout,
    WifiList,
    WifiScan,
    WifiAdd,
    WifiRemove,
    AgentInfo,
    AgentScreenshot,
    AgentWait,
    AgentActions,
}

fn endpoint(path: &str) -> Option<(Method, Endpoint)> {
    use Endpoint::*;
    Some(match path.to_ascii_lowercase().as_str() {
        "kvm/screen.mjpeg" => (Method::GET, ScreenMjpeg),
        "kvm/screen.webrtc" => (Method::POST, ScreenWebRtc),
        "kvm/keyboard" => (Method::POST, Keyboard),
        "kvm/keyboard/leds" => (Method::GET, KeyboardLeds),
        "kvm/pointer" => (Method::POST, Pointer),
        "kvm/events" => (Method::GET, Events),
        "kvm/usb/state" => (Method::GET, UsbState),
        "kvm/usb/attach" => (Method::POST, UsbAttach),
        "kvm/usb/detach" => (Method::POST, UsbDetach),
        "kvm/info" => (Method::GET, Info),
        "kvm/agents/pause" => (Method::POST, AgentsPause),
        "kvm/password" => (Method::POST, Password),
        "kvm/login" => (Method::POST, Login),
        "kvm/logout" => (Method::POST, Logout),
        "kvm/wifi" => (Method::GET, WifiList),
        "kvm/wifi/scan" => (Method::GET, WifiScan),
        "kvm/wifi/add" => (Method::POST, WifiAdd),
        "kvm/wifi/remove" => (Method::POST, WifiRemove),
        "api/agent/v1/info" => (Method::GET, AgentInfo),
        "api/agent/v1/screenshot" => (Method::GET, AgentScreenshot),
        "api/agent/v1/wait" => (Method::GET, AgentWait),
        "api/agent/v1/actions" => (Method::POST, AgentActions),
        _ => return None,
    })
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(dispatch).with_state(app)
}

async fn dispatch(State(app): State<Arc<App>>, req: Request) -> Response {
    let mut response = route(app, req).await;
    // No page may show the web UI in a frame (it would take clicks meant for itself), and
    // nothing is read as another type than the one it is sent as.
    let headers = response.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'none'"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

async fn route(app: Arc<App>, req: Request) -> Response {
    let conn = req.extensions().get::<ConnInfo>().copied().unwrap_or(ConnInfo { tls: false, remote: None, local: None });
    // The setup page stays plain HTTP: phones look for captive portals over HTTP.
    let setup = on_setup_network(&app, conn);
    // A web page can point a DNS name of its own at the Pi (DNS rebinding) and then reach it
    // as its own origin, so `Origin` matches `Host`: only the Pi's own names and IP
    // addresses are served. On the setup network any other name gets the setup page, as
    // phones expect from a captive portal.
    if !known_host(&app.config.host_names, &req) {
        if setup {
            let mut response = status(StatusCode::FOUND);
            response.headers_mut().insert(header::LOCATION, HeaderValue::from_static(SETUP_PAGE));
            return response;
        }
        let mut response = bad_request_text("Unknown host name: open the Pi by its IP address or its own name, or start the server with --allow-host");
        *response.status_mut() = StatusCode::MISDIRECTED_REQUEST;
        return response;
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) && foreign_origin(&req) {
        return status(StatusCode::FORBIDDEN);
    }
    if let Some(port) = app.config.redirect_https_port.filter(|p| *p > 0)
        && !conn.tls
        && !setup
    {
        return https_redirect(&req, port);
    }
    let decoded = percent_encoding::percent_decode_str(req.uri().path()).decode_utf8_lossy().into_owned();
    let path = decoded.trim_matches('/');
    let method = req.method().clone();

    if let Some((allowed, endpoint)) = endpoint(path) {
        if setup && !matches!(endpoint, Endpoint::Info | Endpoint::WifiList | Endpoint::WifiScan | Endpoint::WifiAdd | Endpoint::Login | Endpoint::Logout) {
            let mut response = bad_request_text("Only the Wi-Fi setup is available on the setup network");
            *response.status_mut() = StatusCode::FORBIDDEN;
            return response;
        }
        // The setup network too: once a password is set, whoever is in range of the open
        // setup network must not change the Pi's network without it.
        let grant = if matches!(endpoint, Endpoint::Login | Endpoint::Logout) {
            Grant::Open // unchecked: only the screen streams use it
        } else {
            let client = conn.remote.map(|a| a.ip().to_canonical());
            let authorization = req.headers().get(header::AUTHORIZATION).map(|v| v.as_bytes());
            match app.auth.grant(authorization, session_token(&req).as_deref(), client).await {
                Some(grant) => grant,
                None => return unauthorized(&req),
            }
        };
        if method != allowed {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        return call(app, endpoint, req, conn, setup, grant).await;
    }

    let gzip = accepts_gzip(&req);
    if let Some(root) = app.config.web_dir.as_deref()
        && let Some(file) = assets::file_asset(root, path)
    {
        if method != Method::GET {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        // The precompressed copy `cargo xtask web` writes next to the file, when it is there.
        let compressed = gzip.then(|| assets::file_asset(root, &format!("{path}.gz"))).flatten();
        let read = match &compressed {
            Some(gz) => assets::read_file_asset(gz).await.map(|a| (a, true)),
            None => assets::read_file_asset(&file).await.map(|a| (a, false)),
        };
        return match read {
            Ok((asset, compressed)) => asset_response(&req, &asset, assets::media_type(path), compressed),
            Err(e) => {
                logger::error(&e.to_string());
                status(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
    }

    if let Some(asset) = app.assets.get(path) {
        if method != Method::GET {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        let compressed = gzip.then(|| app.assets.get(&format!("{path}.gz"))).flatten();
        return match compressed {
            Some(gz) => asset_response(&req, gz, asset.media_type, true),
            None => asset_response(&req, asset, asset.media_type, false),
        };
    }

    if setup {
        // The setup page for any other address: phones check a page of their own when they
        // join a network, and show this one as a captive portal.
        let mut response = status(StatusCode::FOUND);
        response.headers_mut().insert(header::LOCATION, HeaderValue::from_static(SETUP_PAGE));
        return response;
    }

    if path.is_empty() || path.eq_ignore_ascii_case("kvm") {
        if method != Method::GET {
            return status(StatusCode::METHOD_NOT_ALLOWED);
        }
        let mut response = status(StatusCode::FOUND);
        response.headers_mut().insert(header::LOCATION, HeaderValue::from_static("/kvm/viewer.html"));
        return response;
    }

    status(StatusCode::NOT_FOUND)
}

const SETUP_PAGE: &str = "http://10.42.0.1/kvm/viewer.html";

/// Whether the client is on the Pi's setup network (`--setup-ap`): it connected to the
/// access point's address, or comes from the access point's subnet while it is on (its
/// clients can also reach the Pi's address on the network it joined).
fn on_setup_network(app: &App, conn: ConnInfo) -> bool {
    let Some(wifi) = app.wifi.as_ref().filter(|w| w.setup_ap().is_some()) else { return false };
    let Ok(ap) = crate::wifi::AP_ADDRESS.parse::<std::net::Ipv4Addr>() else { return false };
    let to_ap = conn.local.is_some_and(|a| a.ip().to_canonical() == std::net::IpAddr::V4(ap));
    let from_ap = wifi.access_point_on()
        && conn.remote.is_some_and(|a| matches!(a.ip().to_canonical(), std::net::IpAddr::V4(ip) if ip.octets()[..3] == ap.octets()[..3]));
    to_ap || from_ap
}

/// The token of the session cookie, if the request has one.
pub fn session_token(req: &Request) -> Option<String> {
    req.headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(kvm::SESSION_COOKIE).and_then(|rest| rest.strip_prefix('=')))
        .map(str::to_owned)
}

/// 401 for a request without the password. The web UI marks its requests with
/// `UsbKVM-Web` and gets no challenge, so the browser leaves the answer to the lock screen;
/// with Basic it would open its own password prompt (browsers send no `Sec-Fetch-*` to a
/// plain HTTP page, so the header is how they are told apart). Other clients (curl, the MCP
/// server) get a Basic challenge.
fn unauthorized(req: &Request) -> Response {
    let mut response = status(StatusCode::UNAUTHORIZED);
    if !req.headers().contains_key(WEB_UI_HEADER) {
        response.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"UsbKVM\", charset=\"UTF-8\""));
    }
    response
}

/// Sent by the web UI with every request.
const WEB_UI_HEADER: &str = "usbkvm-web";

/// `setup`: the request came over the setup network (decided once, in [`dispatch`]).
async fn call(app: Arc<App>, endpoint: Endpoint, req: Request, conn: ConnInfo, setup: bool, grant: Grant) -> Response {
    use Endpoint::*;
    match endpoint {
        ScreenMjpeg => kvm::screen_mjpeg(app, req, grant).await,
        ScreenWebRtc => kvm::screen_webrtc(app, req, conn, grant).await,
        Keyboard => kvm::keyboard(app, req).await,
        KeyboardLeds => kvm::keyboard_leds(app).await,
        Pointer => kvm::pointer(app, req).await,
        Events => kvm::events(app, req).await,
        UsbState => kvm::usb_state(app).await,
        UsbAttach => kvm::usb_attach(app, req, true).await,
        UsbDetach => kvm::usb_attach(app, req, false).await,
        Info => kvm::info(app, setup).await,
        AgentsPause => kvm::agents_pause(app, req).await,
        Password => kvm::password(app, req, conn).await,
        Login => kvm::login(app, req, conn).await,
        Logout => kvm::logout(app, req, conn).await,
        WifiList => kvm::wifi_list(app).await,
        WifiScan => kvm::wifi_scan(app).await,
        WifiAdd => kvm::wifi_add(app, req, setup).await,
        WifiRemove => kvm::wifi_remove(app, req).await,
        AgentInfo => crate::agent::api::info(app).await,
        AgentScreenshot => crate::agent::api::screenshot(app, req).await,
        AgentWait => crate::agent::api::wait(app, req).await,
        AgentActions => crate::agent::api::actions(app, req).await,
    }
}

/// Whether the request carries an `Origin` (browsers send it on cross-site POSTs, even
/// no-cors ones) whose host[:port] is not the `Host`. `Origin: null` is foreign; no
/// `Origin` (curl, the MCP server) is not.
fn foreign_origin(req: &Request) -> bool {
    let Some(origin) = req.headers().get(header::ORIGIN) else {
        return false;
    };
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).or_else(|| req.uri().authority().map(|a| a.as_str()));
    let origin_host = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, rest)| rest);
    !matches!((origin_host, host), (Some(o), Some(h)) if o.eq_ignore_ascii_case(h))
}

/// Whether the request names one of `names` or an IP address (`Host`, or the authority of
/// an HTTP/2 request). One that names none (HTTP/1.0) passes: browsers always send it.
fn known_host(names: &[String], req: &Request) -> bool {
    let Some(host) = req.headers().get(header::HOST).map(|h| h.to_str().ok()).unwrap_or_else(|| req.uri().authority().map(|a| a.as_str())) else {
        return req.headers().get(header::HOST).is_none();
    };
    let host = host_without_port(host.trim());
    let literal = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if literal.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    names.contains(&name)
}

/// Host without its port (`example:8080` to `example`, `[::1]:80` to `[::1]`).
fn host_without_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.find(']').map_or(host, |i| &host[..=i]);
    }
    match host.rfind(':') {
        Some(i) if host.matches(':').count() == 1 => &host[..i],
        _ => host,
    }
}

/// 307 to the same target on the HTTPS port; 400 for targets that are
/// not a path (absolute-form or `*`).
fn https_redirect(req: &Request, port: u16) -> Response {
    let uri = req.uri();
    let raw = uri.path_and_query().map(|p| p.as_str()).unwrap_or("");
    if uri.scheme().is_some() || !raw.starts_with('/') {
        return status(StatusCode::BAD_REQUEST);
    }
    let host =
        req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).map(str::to_owned).or_else(|| uri.authority().map(|a| a.to_string())).unwrap_or_default();
    let host = host_without_port(&host);
    let location = if port == 443 { format!("https://{host}{raw}") } else { format!("https://{host}:{port}{raw}") };
    let mut response = status(StatusCode::TEMPORARY_REDIRECT);
    match HeaderValue::from_str(&location) {
        Ok(v) => {
            response.headers_mut().insert(header::LOCATION, v);
            response
        }
        Err(_) => status(StatusCode::BAD_REQUEST),
    }
}

/// Whether the client takes gzip (`Accept-Encoding: gzip`, not with `q=0`).
fn accepts_gzip(req: &Request) -> bool {
    req.headers().get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|coding| {
        let mut parts = coding.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default();
        let refused = parts.any(|p| p.strip_prefix("q=").and_then(|q| q.trim().parse::<f32>().ok()) == Some(0.0));
        (name.eq_ignore_ascii_case("gzip") || name == "*") && !refused
    })
}

/// A static asset (`content`, gzip-encoded when `compressed`) served as `media_type`, or
/// 304 when the client already has this version (`If-None-Match`, else
/// `If-Modified-Since`).
fn asset_response(req: &Request, asset: &Asset, media_type: &str, compressed: bool) -> Response {
    let modified = asset.modified.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let etag = format!("\"{:x}-{:x}{}\"", asset.content.len(), modified, if compressed { "-gz" } else { "" });
    let unchanged = match req.headers().get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        Some(tags) => tags.split(',').any(|t| t.trim() == etag || t.trim() == "*"),
        None => req
            .headers()
            .get(header::IF_MODIFIED_SINCE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| httpdate::parse_http_date(v).ok())
            .and_then(|since| since.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|since| since.as_secs() >= modified),
    };
    // Text gets a charset; binary types (the web UI's WebAssembly must be exactly
    // `application/wasm` for streaming compilation) do not.
    let text = media_type.starts_with("text/") || matches!(media_type, "application/javascript" | "application/json" | "image/svg+xml");
    let mut builder = Response::builder()
        .header(header::LAST_MODIFIED, httpdate::fmt_http_date(asset.modified))
        .header(header::ETAG, &etag)
        // The web UI can change on disk (`--web-dir`) while pages are open: always revalidate.
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::VARY, "Accept-Encoding");
    if unchanged {
        return builder.status(StatusCode::NOT_MODIFIED).body(Body::empty()).unwrap();
    }
    builder = builder
        .header(header::CONTENT_LENGTH, asset.content.len())
        .header(header::CONTENT_TYPE, if text { format!("{media_type}; charset=utf-8") } else { media_type.to_owned() });
    if compressed {
        builder = builder.header(header::CONTENT_ENCODING, "gzip");
    }
    builder.body(Body::from(asset.content.clone())).unwrap()
}

/// A response with only a status code (`Content-Length: 0`).
pub fn status(code: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = code;
    response
}

/// JSON with `Content-Type: application/json; charset=utf-8`, encoded by
/// [`to_json_bytes`].
pub fn json<T: Serialize + ?Sized>(code: StatusCode, value: &T) -> Response {
    let body = to_json_bytes(value);
    Response::builder()
        .status(code)
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}

/// 400 with a `text/plain` message.
pub fn bad_request_text(message: &str) -> Response {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, message.len())
        .body(Body::from(message.to_owned()))
        .unwrap()
}

/// Reads a request body: needs a Content-Length (411), above 0 (400) and at most
/// `max` bytes (413), within [`server::REQUEST_TIMEOUT`] (408).
#[allow(clippy::result_large_err)]
pub async fn read_body(req: Request, max: usize) -> Result<Bytes, Response> {
    let length = match req.headers().get(header::CONTENT_LENGTH) {
        None => return Err(status(StatusCode::LENGTH_REQUIRED)),
        Some(v) => v.to_str().ok().and_then(|v| v.trim().parse::<i64>().ok()),
    };
    let Some(length) = length else {
        return Err(status(StatusCode::BAD_REQUEST));
    };
    if length <= 0 {
        return Err(status(StatusCode::BAD_REQUEST));
    }
    if length as u64 > max as u64 {
        return Err(status(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let body = http_body_util::Limited::new(req.into_body(), max);
    let Ok(read) = tokio::time::timeout(server::REQUEST_TIMEOUT, body.collect()).await else {
        return Err(status(StatusCode::REQUEST_TIMEOUT));
    };
    match read {
        Ok(collected) => {
            let bytes = collected.to_bytes();
            if bytes.len() as i64 != length {
                return Err(status(StatusCode::BAD_REQUEST));
            }
            Ok(bytes)
        }
        Err(_) => Err(status(StatusCode::BAD_REQUEST)),
    }
}

/// One `name=value` of a query string, percent-decoded (`+` is a space).
pub struct QueryPair {
    pub name: String,
    pub value: String,
    /// Whether the encoded value was empty.
    pub value_empty: bool,
}

pub fn query_pairs(uri: &http::Uri) -> Vec<QueryPair> {
    let decode = |s: &str| percent_encoding::percent_decode_str(&s.replace('+', " ")).decode_utf8_lossy().into_owned();
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|segment| {
            let (name, value) = segment.split_once('=').unwrap_or((segment, ""));
            QueryPair { name: decode(name), value: decode(value), value_empty: value.is_empty() }
        })
        .collect()
}

/// A `u32` with surrounding white space and a sign allowed (`-0` parses).
pub fn parse_uint_integer(value: &str) -> Option<u32> {
    let v = value.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}'));
    let (negative, digits) = match v.as_bytes().first() {
        Some(b'+') => (false, &v[1..]),
        Some(b'-') => (true, &v[1..]),
        _ => (false, v),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = digits.trim_start_matches('0').parse().unwrap_or(if digits.trim_start_matches('0').is_empty() { 0 } else { u64::MAX });
    if negative {
        return (n == 0).then_some(0);
    }
    u32::try_from(n).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uint_parsing() {
        assert_eq!(parse_uint_integer("42"), Some(42));
        assert_eq!(parse_uint_integer(" +42 "), Some(42));
        assert_eq!(parse_uint_integer("-0"), Some(0));
        assert_eq!(parse_uint_integer("-1"), None);
        assert_eq!(parse_uint_integer("4294967295"), Some(u32::MAX));
        assert_eq!(parse_uint_integer("4294967296"), None);
        assert_eq!(parse_uint_integer("99999999999999999999999"), None);
        assert_eq!(parse_uint_integer(""), None);
        assert_eq!(parse_uint_integer("1.0"), None);
    }

    #[test]
    fn hosts() {
        assert_eq!(host_without_port("usbkvm.local"), "usbkvm.local");
        assert_eq!(host_without_port("usbkvm.local:8080"), "usbkvm.local");
        assert_eq!(host_without_port("[::1]:80"), "[::1]");
        assert_eq!(host_without_port("10.0.0.2:80"), "10.0.0.2");
    }

    #[test]
    fn redirect_location() {
        let req = |target: &str, host: &str| http::Request::builder().uri(target).header("host", host).body(Body::empty()).unwrap();
        let r = https_redirect(&req("/kvm/viewer.html?x=1", "usbkvm.local"), 443);
        assert_eq!(r.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(r.headers()["location"], "https://usbkvm.local/kvm/viewer.html?x=1");
        let r = https_redirect(&req("/", "10.0.0.2:80"), 8443);
        assert_eq!(r.headers()["location"], "https://10.0.0.2:8443/");
        let r = https_redirect(&req("http://usbkvm.local/", "usbkvm.local"), 443);
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn queries() {
        let uri: http::Uri = "/x?a=1&&b=hello+world%21&c&queueId=".parse().unwrap();
        let q = query_pairs(&uri);
        assert_eq!(q.len(), 4);
        assert_eq!((q[1].name.as_str(), q[1].value.as_str()), ("b", "hello world!"));
        assert!(q[2].value_empty && q[3].value_empty);
    }
}
