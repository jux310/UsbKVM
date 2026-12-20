//! The WebRTC screen stream end to end: a str0m client offers, the daemon answers over HTTP,
//! ICE, DTLS and SRTP run over UDP on localhost, and the access units of the (fake) H.264
//! encoder arrive whole; dropping the HTTP response ends the session.

mod common;

use std::time::{Duration, Instant};

use common::*;
use http::{Method, StatusCode};
use str0m::change::SdpAnswer;
use str0m::media::{Direction, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::net::UdpSocket;
use usbkvm::api_types::WebRtcOffer;

fn access_unit(key: bool, fill: u8) -> Vec<u8> {
    let mut au = Vec::new();
    if key {
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28, 0xda, 0x01, 0x40, 0x16, 0xe8]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
    }
    au.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
    // Larger than one packet: FU-A fragments.
    au.extend(std::iter::repeat_n(fill, 5000));
    au
}

#[tokio::test(flavor = "multi_thread")]
async fn webrtc_stream_delivers_access_units() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    // No encoder: 404, so the viewer uses JPEG.
    let offer_body = serde_json::to_vec(&WebRtcOffer { sdp: "v=0".into() }).unwrap();
    let (status, _, _) = send(s.addr(), Method::POST, "/kvm/screen.webrtc", &[("content-type", "application/json")], Some(&offer_body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    s.video.enable_h264();
    let (status, _, _) = send(s.addr(), Method::POST, "/kvm/screen.webrtc", &[("content-type", "application/json")], Some(&offer_body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = socket.local_addr().unwrap();
    // Chrome's offer has the playout delay extension at 5; here at 9, so the answer must follow the offer.
    let mut rtc = Rtc::builder()
        .set_crypto_provider(usbkvm::webrtc::crypto_provider())
        .clear_codecs()
        .enable_h264(true)
        .set_extension(9, str0m::rtp::Extension::PlayoutDelay)
        .build(Instant::now());
    let mut change = rtc.sdp_api();
    change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, pending) = change.apply().unwrap();
    // The viewer posts its offer before gathering candidates: the server learns the client's
    // address from its ICE checks.
    assert!(!offer.to_sdp_string().contains("a=candidate"), "{offer}");
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());

    let body = serde_json::to_vec(&WebRtcOffer { sdp: offer.to_sdp_string() }).unwrap();
    let mut response = send_streaming(s.addr(), Method::POST, "/kvm/screen.webrtc", &[("content-type", "application/json")], Some(&body)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let head = read_at_least(response.body_mut(), 4).await;
    let length = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
    let mut answer = head[4..].to_vec();
    if answer.len() < length {
        answer.extend(read_at_least(response.body_mut(), length - answer.len()).await);
    }
    assert_eq!(answer.len(), length, "nothing after the answer until the session ends");
    let answer = std::str::from_utf8(&answer).unwrap();
    assert!(answer.contains("a=extmap:9 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay"), "{answer}");
    let answer = SdpAnswer::from_sdp_string(answer).unwrap();
    rtc.sdp_api().accept_answer(pending, answer).unwrap();
    assert_eq!(usbkvm::webrtc::sessions(), 1);

    let key = access_unit(true, 0xab);
    let delta = access_unit(false, 0xcd);
    let mut received = Vec::new();
    let mut buf = vec![0u8; 2048];
    let mut sent_key = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while received.len() < 2 {
        assert!(Instant::now() < deadline, "no media within 20 s");
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    socket.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::MediaData(data)) => {
                    // Playout delay 0: shown as soon as decoded.
                    assert_eq!(data.ext_vals.play_delay_max.map(|t| t.numer()), Some(0));
                    received.push(data.data.clone())
                }
                Output::Event(_) => {}
            }
        };
        // Once the session subscribed (after it connected), a keyframe, then a delta frame.
        if !sent_key {
            sent_key = s.video.send_h264(64, 48, true, &key) > 0;
        } else if received.len() == 1 {
            s.video.send_h264(64, 48, false, &delta);
        }
        let wait = timeout.saturating_duration_since(Instant::now()).min(Duration::from_millis(20));
        let input = match tokio::time::timeout(wait, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, source))) => {
                Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: local, contents: buf[..n].try_into().unwrap() })
            }
            _ => Input::Timeout(Instant::now()),
        };
        rtc.handle_input(input).unwrap();
    }
    let payload = |au: &[u8]| au[au.len() - 5000..].to_vec();
    assert!(received[0].ends_with(&payload(&key)), "keyframe arrives whole");
    assert!(received[0].windows(5).any(|w| w == [0, 0, 1, 0x67, 0x42] || w == [0, 0, 0, 1, 0x67]), "with its SPS");
    assert!(received[1].ends_with(&payload(&delta)), "delta frame arrives whole");

    // The browser goes: the session ends with its request.
    drop(response);
    let deadline = Instant::now() + Duration::from_secs(5);
    while usbkvm::webrtc::sessions() > 0 {
        assert!(Instant::now() < deadline, "the session outlived its request");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
