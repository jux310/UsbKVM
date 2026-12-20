//! Listeners: plain listeners speak HTTP/1.1, TLS listeners
//! HTTP/1.1 and HTTP/2 (ALPN). At most 64 connections at a time and 16 from one address,
//! 32 concurrent HTTP/2 streams per connection (a browser shares one among its tabs), idle HTTP/2 connections pinged and closed
//! when the peer stops answering; listen backlog 16, TCP_NODELAY, IPv6 wildcard listeners
//! also take IPv4.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::ServiceExt;

use super::ConnInfo;
use crate::cli::ListenOption;
use crate::logger;
use crate::tls::{self, CertifiedKey};

const MAX_CONNECTIONS: usize = 64;
const MAX_CONNECTIONS_PER_ADDRESS: usize = 16;
const MAX_HTTP2_STREAMS: u32 = 32;
const BACKLOG: i32 = 16;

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
    let acceptor = bound.tls.map(tokio_rustls::TlsAcceptor::from);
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
        let _ = stream.set_nodelay(true);
        let local = stream.local_addr().ok();
        let router = router.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let _permit = (permit, slot);
            let info = ConnInfo { tls: acceptor.is_some(), remote: Some(remote), local };
            let service = hyper::service::service_fn(move |mut req: http::Request<Incoming>| {
                req.extensions_mut().insert(info);
                router.clone().oneshot(req)
            });
            let result = match acceptor {
                None => {
                    hyper::server::conn::http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(30))
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                }
                Some(acceptor) => {
                    let tls_stream = match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            logger::debug(|| format!("TLS handshake with {remote}: {e}"));
                            return;
                        }
                        Err(_) => return,
                    };
                    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                    builder.http1().timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(30));
                    builder
                        .http2()
                        .timer(TokioTimer::new())
                        .max_concurrent_streams(MAX_HTTP2_STREAMS)
                        .keep_alive_interval(Duration::from_secs(30))
                        .keep_alive_timeout(Duration::from_secs(20));
                    builder
                        .serve_connection(TokioIo::new(tls_stream), service)
                        .await
                        .map_err(|e| {
                            logger::debug(|| format!("connection {remote}: {e}"));
                        })
                        .ok();
                    return;
                }
            };
            if let Err(e) = result {
                logger::debug(|| format!("connection {remote}: {e}"));
            }
        });
    }
}
