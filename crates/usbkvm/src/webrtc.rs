//! The H.264 screen stream over WebRTC, which browsers take on a plain HTTP page (WebCodecs
//! needs HTTPS). The browser posts its SDP offer to `/kvm/screen.webrtc`; the answer comes back
//! at the start of the response, which then stays open while the session runs: when the
//! browser drops the request the session ends, and when the session ends (the browser stopped
//! answering, the encoder went away, or what let the request in no longer would) the response
//! ends and the viewer reconnects.
//!
//! One session is one str0m `Rtc` (ICE-lite, DTLS-SRTP, H.264 only, video sent only) on its
//! own UDP socket bound to the Pi's address the browser reached over HTTP, fed with the access
//! units of the shared H.264 encoder. A viewer joining gets a keyframe; picture loss reports
//! (PLI, FIR) ask the encoder for one; lost packets are resent from str0m's buffer (NACK).

pub mod crypto;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;

use crate::app::App;
use crate::backend::PacketStream;
use crate::logger;

/// Sessions at a time; each is a task, a socket and up to a few MB of resend buffer.
pub const MAX_SESSIONS: usize = 4;
/// Time for ICE and DTLS to complete after the answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Browsers check consent every 4-6 s and send RTCP reports every second or so.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(12);
/// RTP packets kept for resends: a 1080p keyframe is up to about 600 of them.
const SEND_BUFFER_PACKETS: usize = 2000;
const SOCKET_SEND_BUFFER: usize = 4 << 20;

static SESSIONS: AtomicUsize = AtomicUsize::new(0);

/// Sessions running now.
pub fn sessions() -> usize {
    SESSIONS.load(Ordering::Acquire)
}

/// The cryptography str0m uses here (for clients in tests too).
pub fn crypto_provider() -> Arc<str0m::crypto::CryptoProvider> {
    crypto::provider()
}

#[derive(Debug)]
pub enum StartError {
    /// Every session slot is taken.
    Busy,
    /// The offer cannot be answered.
    Offer(String),
    Io(std::io::Error),
}

/// A running session: dropping it ends the session; `ended` resolves when it ends by itself.
pub struct Session {
    pub _stop: oneshot::Sender<()>,
    pub ended: oneshot::Receiver<()>,
}

/// Answers `offer` and starts the session. `local` is the Pi's address the browser reached.
pub async fn start(app: Arc<App>, offer: &str, local: SocketAddr) -> Result<(String, Session), StartError> {
    let slot = Slot::take().ok_or(StartError::Busy)?;
    let offer = SdpOffer::from_sdp_string(offer).map_err(|e| StartError::Offer(format!("Invalid SDP offer: {e}")))?;
    let socket = bind(media_address(local)).map_err(StartError::Io)?;
    let local_addr = socket.local_addr().map_err(StartError::Io)?;

    let mut rtc = Rtc::builder()
        .set_crypto_provider(crypto::provider())
        .set_ice_lite(true)
        .clear_codecs()
        .enable_h264(true)
        // Playout delay 0 (see `write`); str0m leaves it out of its default extensions.
        // The answer takes the offer's id for it.
        .set_extension(5, str0m::rtp::Extension::PlayoutDelay)
        .set_send_buffer_video(SEND_BUFFER_PACKETS)
        .set_stats_interval(None)
        .build(Instant::now());
    let candidate = Candidate::host(local_addr, "udp").map_err(|e| StartError::Offer(e.to_string()))?;
    rtc.add_local_candidate(candidate);
    let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| StartError::Offer(format!("Cannot answer the SDP offer: {e}")))?;

    let (stop_tx, stop_rx) = oneshot::channel();
    let (ended_tx, ended_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _slot = slot;
        let _ended = ended_tx;
        let peer = Peer { app, rtc, socket, local: local_addr, start: Instant::now(), video: None, frames: None, connected: false };
        peer.run(stop_rx).await;
    });
    Ok((answer.to_sdp_string(), Session { _stop: stop_tx, ended: ended_rx }))
}

/// Where the media goes: the address the browser reached over HTTP, but over IPv6 the IPv4
/// address of the same interface when it has one (an IPv6 link-local candidate cannot carry
/// its interface, and browsers skip them). Port 0.
fn media_address(local: SocketAddr) -> SocketAddr {
    let ip = local.ip().to_canonical();
    let SocketAddr::V6(v6) = local else { return SocketAddr::new(ip, 0) };
    if ip.is_ipv4() {
        return SocketAddr::new(ip, 0);
    }
    let addresses = interface_addresses();
    let interface = if v6.scope_id() != 0 {
        addresses.iter().find(|(_, index, _)| *index == v6.scope_id()).map(|(name, _, _)| name.clone())
    } else {
        addresses.iter().find(|(_, _, a)| *a == ip).map(|(name, _, _)| name.clone())
    };
    let ipv4 = interface.and_then(|name| addresses.iter().find(|(n, _, a)| *n == name && a.is_ipv4()).map(|(_, _, a)| *a));
    match ipv4 {
        Some(ipv4) => SocketAddr::new(ipv4, 0),
        None => SocketAddr::V6(std::net::SocketAddrV6::new(*v6.ip(), 0, 0, v6.scope_id())),
    }
}

/// (interface name, interface index, address) of every IP address of the machine.
fn interface_addresses() -> Vec<(String, u32, IpAddr)> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that freeifaddrs releases; every
    // pointer is checked before it is read and nothing is kept past freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut entry = list;
        while !entry.is_null() {
            let e = &*entry;
            entry = e.ifa_next;
            if e.ifa_addr.is_null() || e.ifa_name.is_null() {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(e.ifa_name).to_string_lossy().into_owned();
            let index = libc::if_nametoindex(e.ifa_name);
            let address = match i32::from((*e.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let a = &*(e.ifa_addr as *const libc::sockaddr_in);
                    IpAddr::from(u32::from_be(a.sin_addr.s_addr).to_be_bytes())
                }
                libc::AF_INET6 => {
                    let a = &*(e.ifa_addr as *const libc::sockaddr_in6);
                    IpAddr::from(a.sin6_addr.s6_addr)
                }
                _ => continue,
            };
            out.push((name, index, address));
        }
        libc::freeifaddrs(list);
    }
    out
}

/// A UDP socket on `addr` with room for a keyframe's burst of packets.
fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, None)?;
    let _ = socket.set_send_buffer_size(SOCKET_SEND_BUFFER);
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    UdpSocket::from_std(socket.into())
}

struct Slot;

impl Slot {
    fn take() -> Option<Slot> {
        if SESSIONS.fetch_add(1, Ordering::AcqRel) < MAX_SESSIONS {
            Some(Slot)
        } else {
            SESSIONS.fetch_sub(1, Ordering::AcqRel);
            None
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Peer {
    app: Arc<App>,
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    start: Instant,
    /// The video m-line and the H.264 payload type the browser accepted.
    video: Option<(Mid, Pt)>,
    /// Subscribed once connected, so the first frame is the keyframe of a joining viewer.
    frames: Option<PacketStream>,
    connected: bool,
}

impl Peer {
    async fn run(mut self, mut stop: oneshot::Receiver<()>) {
        let mut buf = vec![0u8; 2048];
        let mut last_input = Instant::now();
        let reason = loop {
            let deadline = match self.drain().await {
                Ok(deadline) => deadline,
                Err(reason) => break reason,
            };
            let now = Instant::now();
            if !self.connected && now - self.start > CONNECT_TIMEOUT {
                break "no connection".into();
            }
            if now - last_input > SILENCE_TIMEOUT {
                break "the browser stopped answering".into();
            }
            let wake = deadline.min(now + Duration::from_secs(1));
            let input = tokio::select! {
                biased;
                _ = &mut stop => break String::new(),
                received = self.socket.recv_from(&mut buf) => match received {
                    Ok((n, source)) => {
                        let Ok(contents) = buf[..n].try_into() else { continue };
                        let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: self.local, contents });
                        // A stray datagram (not this session's peer or ICE) neither keeps the
                        // session alive nor reaches its error path.
                        if !self.rtc.accepts(&input) {
                            continue;
                        }
                        last_input = Instant::now();
                        input
                    }
                    Err(e) if logger::is_io_error_ignored(&e) || e.kind() == std::io::ErrorKind::ConnectionRefused => continue,
                    Err(e) => break format!("receive: {e}"),
                },
                frame = next_frame(&mut self.frames) => match frame {
                    Some(frame) => {
                        self.write(&frame);
                        continue;
                    }
                    None => break "the H.264 stream ended".into(),
                },
                _ = tokio::time::sleep_until(wake.into()) => Input::Timeout(Instant::now()),
            };
            if let Err(e) = self.rtc.handle_input(input) {
                break format!("{e}");
            }
        };
        if !reason.is_empty() {
            logger::debug(|| format!("WebRTC session ended: {reason}"));
        }
        // RTCP BYE and DTLS close_notify, so the browser lets go at once.
        if self.rtc.close().is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(200), self.drain()).await;
        }
    }

    /// Polls the session until it has nothing more to do now; returns when to poll it next.
    async fn drain(&mut self) -> Result<Instant, String> {
        loop {
            if !self.rtc.is_alive() {
                return Err("closed".into());
            }
            match self.rtc.poll_output().map_err(|e| e.to_string())? {
                Output::Timeout(at) => return Ok(at),
                Output::Transmit(t) => {
                    if let Err(e) = self.socket.send_to(&t.contents, t.destination).await
                        && !logger::is_io_error_ignored(&e)
                    {
                        logger::debug(|| format!("WebRTC send to {}: {e}", t.destination));
                    }
                }
                Output::Event(event) => self.on_event(event)?,
            }
        }
    }

    fn on_event(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::MediaAdded(media) => {
                let pt = self.rtc.writer(media.mid).and_then(|w| w.payload_params().find(|p| is_our_h264(p)).map(|p| p.pt()));
                match pt {
                    Some(pt) => self.video = Some((media.mid, pt)),
                    None => return Err("the browser accepts no H.264 the encoder makes".into()),
                }
            }
            Event::Connected => {
                self.connected = true;
                if self.frames.is_none() {
                    self.frames = Some(self.app.video.subscribe_h264());
                }
            }
            Event::KeyframeRequest(_) => self.app.video.request_h264_keyframe(),
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => return Err("ICE disconnected".into()),
            Event::Closed => return Err("the browser closed the connection".into()),
            _ => {}
        }
        Ok(())
    }

    /// Sends one `video/h264+frames` record (12-byte header, one Annex B access unit).
    fn write(&mut self, frame: &Bytes) {
        let Some((mid, pt)) = self.video else { return };
        let Some(access_unit) = frame.get(video::wire::H264_HEADER_SIZE..).filter(|a| !a.is_empty()) else { return };
        let now = Instant::now();
        let rtp_time = MediaTime::from_micros((now - self.start).as_micros() as u64).rebase(str0m::media::Frequency::NINETY_KHZ);
        let Some(writer) = self.rtc.writer(mid) else { return };
        // Playout delay 0: the browser shows each frame as soon as it is decoded.
        if let Err(e) = writer.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(pt, now, rtp_time, access_unit) {
            logger::debug(|| format!("WebRTC write: {e}"));
        }
    }
}

/// H.264 that decoders of the encoder's stream accept: Constrained Baseline (the VideoCore's
/// profile) in packetization mode 1 (FU-A fragments, needed for frames over one packet).
///
/// The level in the offer is not a limit here. Browsers offer level 3.1 for every H.264
/// payload (Chrome: `42e01f`, and no `max-fs`), which caps the frame at 3600 macroblocks
/// (1280x720), while the screen is 1600x900 (5700) or larger: honouring it would leave no
/// browser with H.264. Their decoders (Chrome's, Firefox's OpenH264 and ffmpeg, Safari's
/// VideoToolbox) take the stream's own level from its SPS; Chrome decoded this 1600x900
/// stream in the measurements (docs/results.md). A receiver whose decoder refused the level
/// would draw no frame, and the viewer (codec Auto) falls back to JPEG after three streams
/// without one.
fn is_our_h264(p: &str0m::format::PayloadParams) -> bool {
    let spec = p.spec();
    let profile = spec.format.profile_level_id.map(|id| id >> 8);
    spec.codec == Codec::H264 && spec.format.packetization_mode == Some(1) && matches!(profile, Some(0x42e0 | 0x4200 | 0x42c0))
}

async fn next_frame(frames: &mut Option<PacketStream>) -> Option<Bytes> {
    match frames {
        Some(frames) => frames.next().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_address_prefers_ipv4_of_the_interface() {
        let v4: SocketAddr = "192.0.2.7:80".parse().unwrap();
        assert_eq!(media_address(v4), "192.0.2.7:0".parse().unwrap());
        let mapped: SocketAddr = "[::ffff:192.0.2.7]:80".parse().unwrap();
        assert_eq!(media_address(mapped), "192.0.2.7:0".parse().unwrap());
        // Loopback over IPv6: the loopback interface's IPv4 address.
        let lo = interface_addresses().into_iter().find(|(_, _, a)| *a == IpAddr::from(std::net::Ipv6Addr::LOCALHOST));
        if let Some((name, _, _)) = lo
            && interface_addresses().iter().any(|(n, _, a)| *n == name && a.is_ipv4())
        {
            assert!(media_address("[::1]:80".parse().unwrap()).is_ipv4());
        }
    }

    #[test]
    fn session_slots() {
        let slots: Vec<_> = std::iter::from_fn(Slot::take).take(MAX_SESSIONS + 1).collect();
        assert_eq!(slots.len(), MAX_SESSIONS);
        drop(slots);
        assert!(Slot::take().is_some());
    }
}
