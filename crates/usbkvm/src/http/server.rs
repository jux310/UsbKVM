//! Listeners: plain listeners speak HTTP/1.1, TLS listeners
//! HTTP/1.1 and HTTP/2 (ALPN). At most 64 connections at a time and 16 from one address,
//! 32 concurrent HTTP/2 streams per connection (a browser shares one among its tabs). A
//! connection is closed when its peer stops answering (TCP keepalive and HTTP/2 pings) or
//! takes over 30 s for a request's head or its body, so none holds its place for ever.
//! Little is queued for a slow client, so the screen streams can skip frames for it. Listen
//! backlog 16, TCP_NODELAY, IPv6 wildcard listeners also take IPv4.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use super::ConnInfo;
use crate::cli::ListenOption;
use crate::logger;
use crate::tls::{self, CertifiedKey};

const MAX_CONNECTIONS: usize = 64;
const MAX_CONNECTIONS_PER_ADDRESS: usize = 16;
const MAX_HTTP2_STREAMS: u32 = 32;
const BACKLOG: i32 = 16;
/// For the head of a request (from the end of the TLS handshake or the last request) and for
/// its body.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A peer that acknowledges nothing, or takes none of the data waiting for it, for this long is
/// dropped.
#[cfg(target_os = "linux")]
const PEER_TIMEOUT: Duration = Duration::from_secs(60);
/// Unsent bytes that hyper and the kernel each queue per connection (HTTP/2: per stream).
/// The screen streams skip frames for a slow viewer only while the frames already taken for
/// it are not waiting here, and the defaults (400 KB and megabytes) hold several.
const SEND_BUFFER: usize = 64 * 1024;

pub struct BoundListener {
    pub listener: TcpListener,
    pub local_addr: SocketAddr,
    pub tls: Option<Arc<rustls::ServerConfig>>,
}

/// Binds every `--listen` endpoint. A TLS listener needs the certificate.
pub fn bind(options: &[ListenOption], cert: Option<&CertifiedKey>) -> Result<Vec<BoundListener>> {
    let mut bound = Vec::with_capacity(options.len());
    for option in options {
        let tls = if option.tls.enabled() {
            let Some(cert) = cert else {
                bail!("A certificate and private key must be specified with --cert/--cert-key to enable TLS");
            };
            Some(tls::server_config(cert, option.tls)?)
        } else {
            None
        };
        let listener = listen(option.addr).with_context(|| format!("Cannot listen on {}", option.addr))?;
        let local_addr = listener.local_addr()?;
        bound.push(BoundListener { listener, local_addr, tls });
    }
    Ok(bound)
}

fn listen(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(BACKLOG)?;
    TcpListener::from_std(socket.into())
}

/// Serves `router` on every listener until the runtime stops.
pub fn serve(listeners: Vec<BoundListener>, router: Router) {
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let per_address = Arc::new(Mutex::new(HashMap::new()));
    for bound in listeners {
        tokio::spawn(accept_loop(bound, router.clone(), connections.clone(), per_address.clone()));
    }
}

/// One connection counted against its address until dropped.
struct AddressSlot {
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl AddressSlot {
    fn take(counts: &Arc<Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<AddressSlot> {
        let mut map = counts.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(ip).or_insert(0);
        if *count >= MAX_CONNECTIONS_PER_ADDRESS {
            return None;
        }
        *count += 1;
        Some(AddressSlot { counts: counts.clone(), ip })
    }
}

impl Drop for AddressSlot {
    fn drop(&mut self) {
        let mut map = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

async fn accept_loop(bound: BoundListener, router: Router, connections: Arc<Semaphore>, per_address: Arc<Mutex<HashMap<IpAddr, usize>>>) {
    let acceptor = bound.tls.map(TlsAcceptor::from);
    loop {
        let (stream, remote) = match bound.listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                logger::debug(|| format!("accept: {e}"));
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            continue; // over the connection limit: close it
        };
        let Some(slot) = AddressSlot::take(&per_address, remote.ip().to_canonical()) else {
            continue;
        };
        configure(&stream);
        let info = ConnInfo { tls: acceptor.is_some(), remote: Some(remote), local: stream.local_addr().ok() };
        let router = router.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let _permit = (permit, slot);
            if let Err(e) = serve_connection(stream, acceptor, router, info).await {
                logger::debug(|| format!("connection {remote}: {e:#}"));
            }
        });
    }
}

fn configure(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let socket = socket2::SockRef::from(stream);
    // A viewer that lost its power or its Wi-Fi closes nothing, and on a still screen nothing
    // is sent to it that would fail.
    let _ = socket.set_tcp_keepalive(&socket2::TcpKeepalive::new().with_time(Duration::from_secs(30)).with_interval(Duration::from_secs(10)));
    #[cfg(target_os = "linux")]
    {
        // For the probes above and for data on its way, which would be sent again for 15 minutes.
        let _ = socket.set_tcp_user_timeout(Some(PEER_TIMEOUT));
        let _ = socket.set_tcp_notsent_lowat(SEND_BUFFER as u32);
    }
}

async fn serve_connection<S>(stream: S, acceptor: Option<TlsAcceptor>, router: Router, info: ConnInfo) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |mut req: http::Request<Incoming>| {
        req.extensions_mut().insert(info);
        router.clone().oneshot(req)
    });
    let Some(acceptor) = acceptor else {
        return hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(REQUEST_TIMEOUT)
            .max_buf_size(SEND_BUFFER)
            .serve_connection(TokioIo::new(stream), service)
            .await
            .map_err(Into::into);
    };
    let tls_stream = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await.context("TLS handshake")?.context("TLS handshake")?;
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new()).header_read_timeout(REQUEST_TIMEOUT).max_buf_size(SEND_BUFFER);
    builder
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(MAX_HTTP2_STREAMS)
        .max_send_buf_size(SEND_BUFFER)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(20));
    builder.serve_connection(TokioIo::new(tls_stream), service).await.map_err(|e| anyhow!(e))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Body;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
    use tokio::time::Instant;

    use super::*;
    use crate::cli::TlsVersions;

    /// The server and a client that trusts its certificate and speaks only `alpn`.
    fn tls_pair(alpn: &str) -> (TlsAcceptor, tokio_rustls::TlsConnector) {
        let (cert_pem, key_pem) = tls::generate_self_signed("pi").unwrap();
        let chain = vec![CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(chain[0].clone()).unwrap();
        let cert = CertifiedKey { chain, key: PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap() };
        let server = tls::server_config(&cert, TlsVersions { tls12: true, tls13: true }).unwrap();
        let mut client = rustls::ClientConfig::builder_with_provider(Arc::new(tls::crypto_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![alpn.into()];
        (server.into(), Arc::new(client).into())
    }

    fn start(stream: DuplexStream, acceptor: Option<TlsAcceptor>, router: Router) {
        let info = ConnInfo { tls: acceptor.is_some(), remote: None, local: None };
        tokio::spawn(serve_connection(stream, acceptor, router, info));
    }

    /// A response body without end; `taken` counts the bytes the server took from it.
    fn endless(taken: Arc<AtomicUsize>) -> Router {
        const CHUNK: &[u8] = &[0; 64 * 1024];
        Router::new().fallback(move || async move {
            Body::from_stream(futures_util::stream::repeat(CHUNK).map(move |chunk| {
                taken.fetch_add(chunk.len(), Ordering::Relaxed);
                Ok::<_, std::io::Error>(Bytes::from_static(chunk))
            }))
        })
    }

    /// The two ends of a connection whose client stops taking data after `limit` bytes.
    fn stalling(limit: u64) -> (DuplexStream, DuplexStream) {
        let (client, near) = duplex(16 * 1024);
        let (far, server) = duplex(16 * 1024);
        tokio::spawn(async move {
            let (mut from_client, mut to_client) = tokio::io::split(near);
            let (from_server, mut to_server) = tokio::io::split(far);
            let mut from_server = from_server.take(limit);
            let _ = tokio::join!(tokio::io::copy(&mut from_client, &mut to_server), tokio::io::copy(&mut from_server, &mut to_client));
            std::future::pending::<()>().await;
        });
        (client, server)
    }

    fn get(uri: &str) -> http::Request<Body> {
        http::Request::builder().uri(uri).header("host", "pi").body(Body::empty()).unwrap()
    }

    // The clock of these tests is paused: it jumps ahead once every task waits.

    #[tokio::test(start_paused = true)]
    async fn a_tls_connection_without_a_request_is_closed() {
        for alpn in ["h2", "http/1.1"] {
            let (acceptor, connector) = tls_pair(alpn);
            let (client, server) = duplex(16 * 1024);
            start(server, Some(acceptor), Router::new());
            let mut client = connector.connect(ServerName::try_from("pi").unwrap(), client).await.unwrap();
            let opened = Instant::now();
            let _ = tokio::time::timeout(REQUEST_TIMEOUT * 4, client.read_to_end(&mut Vec::new())).await.expect("still open");
            assert!(opened.elapsed() >= REQUEST_TIMEOUT, "{alpn}: {:?}", opened.elapsed());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_http2_connection_stays_open_between_requests() {
        let (acceptor, connector) = tls_pair("h2");
        let (client, server) = duplex(16 * 1024);
        start(server, Some(acceptor), Router::new());
        let client = connector.connect(ServerName::try_from("pi").unwrap(), client).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(client)).await.unwrap();
        tokio::spawn(connection);
        for _ in 0..2 {
            assert_eq!(sender.send_request(get("https://pi/")).await.unwrap().status(), http::StatusCode::NOT_FOUND);
            tokio::time::sleep(REQUEST_TIMEOUT * 4).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_body_that_never_comes_ends_the_connection() {
        let router = Router::new().fallback(|req| async { super::super::read_body(req, 100).await.map(|_| ()) });
        let (mut client, server) = duplex(16 * 1024);
        start(server, None, router);
        client.write_all(b"POST / HTTP/1.1\r\nhost: pi\r\ncontent-length: 10\r\n\r\nhalf").await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(REQUEST_TIMEOUT * 4, client.read_to_string(&mut answer)).await.expect("still open").unwrap();
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
    }

    /// The screen streams skip frames for a slow viewer, which works only while the frames
    /// taken for it do not pile up on their way out.
    #[tokio::test(start_paused = true)]
    async fn little_is_queued_for_a_client_that_stops_reading() {
        const QUEUED: usize = 256 * 1024;
        let (client, server) = stalling(32 * 1024);
        let taken = Arc::new(AtomicUsize::new(0));
        start(server, None, endless(taken.clone()));
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client)).await.unwrap();
        tokio::spawn(connection);
        let _response = sender.send_request(get("/")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(taken.load(Ordering::Relaxed) < QUEUED, "HTTP/1.1: {taken:?}");

        let (acceptor, connector) = tls_pair("http/1.1");
        let (client, server) = stalling(32 * 1024);
        let taken = Arc::new(AtomicUsize::new(0));
        start(server, Some(acceptor), endless(taken.clone()));
        let client = connector.connect(ServerName::try_from("pi").unwrap(), client).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client)).await.unwrap();
        tokio::spawn(connection);
        let _response = sender.send_request(get("/")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(taken.load(Ordering::Relaxed) < QUEUED, "HTTP/1.1 over TLS: {taken:?}");

        let (acceptor, connector) = tls_pair("h2");
        let (client, server) = stalling(32 * 1024);
        let taken = Arc::new(AtomicUsize::new(0));
        start(server, Some(acceptor), endless(taken.clone()));
        let client = connector.connect(ServerName::try_from("pi").unwrap(), client).await.unwrap();
        // Windows like a browser's, which hold back nothing.
        let (mut sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(6 << 20)
            .initial_connection_window_size(15 << 20)
            .handshake(TokioIo::new(client))
            .await
            .unwrap();
        tokio::spawn(connection);
        let _response = sender.send_request(get("https://pi/")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(taken.load(Ordering::Relaxed) < QUEUED, "HTTP/2: {taken:?}");
    }

    #[tokio::test]
    async fn accepted_sockets_notice_a_vanished_peer() {
        let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        configure(&stream);
        let socket = socket2::SockRef::from(&stream);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.tcp_keepalive_time().unwrap(), Duration::from_secs(30));
        #[cfg(target_os = "linux")]
        {
            assert_eq!(socket.tcp_user_timeout().unwrap(), Some(PEER_TIMEOUT));
            assert_eq!(socket.tcp_notsent_lowat().unwrap(), SEND_BUFFER as u32);
        }
    }
}
