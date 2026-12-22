//! HTTPS with a certificate created on first start, TLS 1.2 and 1.3, HTTP/1.1 and HTTP/2.

mod common;

use std::sync::Arc;

use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CipherSuite, DigitallySignedStruct, SignatureScheme};

/// Accepts the self-signed certificate after checking it is the one on disk.
#[derive(Debug)]
struct ExpectCert(CertificateDer<'static>);

impl ServerCertVerifier for ExpectCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        assert_eq!(end_entity.as_ref(), self.0.as_ref());
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &usbkvm::tls::crypto_provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &usbkvm::tls::crypto_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        usbkvm::tls::crypto_provider().signature_verification_algorithms.supported_schemes()
    }
}

async fn https_get(
    addr: std::net::SocketAddr,
    cert: &CertificateDer<'static>,
    version: &'static rustls::SupportedProtocolVersion,
    h2: bool,
) -> (http::StatusCode, http::Version, String, Option<CipherSuite>) {
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(usbkvm::tls::crypto_provider()))
        .with_protocol_versions(&[version])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ExpectCert(cert.clone())))
        .with_no_client_auth();
    config.alpn_protocols = if h2 { vec![b"h2".to_vec()] } else { vec![b"http/1.1".to_vec()] };
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let tls = connector.connect(ServerName::try_from("usbkvm.local").unwrap(), tcp).await.expect("TLS handshake");
    let negotiated = tls.get_ref().1.negotiated_cipher_suite().map(|s| s.suite());
    let req = http::Request::builder().uri(format!("https://{addr}/kvm/usb/state")).header("host", "usbkvm.local").body(Full::new(Bytes::new())).unwrap();
    let response = if h2 {
        let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn);
        sender.send_request(req).await.unwrap()
    } else {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(conn);
        let req = http::Request::builder().uri("/kvm/usb/state").header("host", "usbkvm.local").body(Full::new(Bytes::new())).unwrap();
        sender.send_request(req).await.unwrap()
    };
    let status = response.status();
    let v = response.version();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, v, String::from_utf8_lossy(&body).into_owned(), negotiated)
}

#[tokio::test]
async fn https_with_auto_created_certificate() {
    let dir = temp_dir("https");
    let cert_path = dir.join("etc/usbkvm/cert.pem");
    let key_path = dir.join("etc/usbkvm/key.pem");
    let s = TestServer::start(&[
        "-l",
        "127.0.0.1:0",
        "-l",
        "127.0.0.1:0,tls",
        "-l",
        "127.0.0.1:0,tls1.2",
        "--cert",
        cert_path.to_str().unwrap(),
        "--cert-key",
        key_path.to_str().unwrap(),
        "--auto-create-cert",
        "--allow-host",
        "usbkvm.local",
    ])
    .await;
    assert!(cert_path.exists() && key_path.exists());
    let pem = std::fs::read(&cert_path).unwrap();
    use rustls::pki_types::pem::PemObject;
    let cert = CertificateDer::from_pem_slice(&pem).unwrap();
    let der = String::from_utf8_lossy(cert.as_ref()).into_owned();
    let host = usbkvm::tls::host_name();
    assert!(der.contains(&format!("{host}.local")), "SAN {host}.local");

    let (status, version, body, negotiated) = https_get(s.addrs[1], &cert, &rustls::version::TLS13, false).await;
    assert_eq!((status, version, body.as_str()), (http::StatusCode::OK, http::Version::HTTP_11, r#"{"attached":true,"absoluteMouse":true}"#));
    // ChaCha20, although this client lists AES first.
    assert_eq!(negotiated, Some(CipherSuite::TLS13_CHACHA20_POLY1305_SHA256));

    let (status, version, _, negotiated) = https_get(s.addrs[1], &cert, &rustls::version::TLS12, true).await;
    assert_eq!((status, version), (http::StatusCode::OK, http::Version::HTTP_2));
    assert_eq!(negotiated, Some(CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256));

    // The tls1.2 listener refuses TLS 1.3.
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(usbkvm::tls::crypto_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ExpectCert(cert.clone())))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tcp = tokio::net::TcpStream::connect(s.addrs[2]).await.unwrap();
    assert!(tokio_rustls::TlsConnector::from(Arc::new(config)).connect(ServerName::try_from("x").unwrap(), tcp).await.is_err());

    // Plain HTTP still works on the plain listener (no --https-redirect).
    let (status, _, _) = s.get("/kvm/usb/state").await;
    assert_eq!(status, http::StatusCode::OK);

    // The second start reuses the files.
    let before = std::fs::read(&cert_path).unwrap();
    let _again =
        TestServer::start(&["-l", "127.0.0.1:0,tls", "--cert", cert_path.to_str().unwrap(), "--cert-key", key_path.to_str().unwrap(), "--auto-create-cert"])
            .await;
    assert_eq!(before, std::fs::read(&cert_path).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn tls_without_certificate_fails() {
    let options = usbkvm::parse_options(&["-l", "127.0.0.1:0,tls"]).unwrap();
    let screen = Arc::new(usbkvm::fake::FakeScreen::new(8, 8));
    let stats = Arc::new(usbkvm::fake::FakeStats::default());
    let parts = usbkvm::app::Parts {
        screen: screen.clone(),
        video: Arc::new(usbkvm::fake::FakeVideo::new(screen, stats.clone())),
        hid: Arc::new(usbkvm::fake::FakeHid::new()),
        usb: Arc::new(usbkvm::fake::FakeUsb::configured()),
        stats,
    };
    let error = usbkvm::start_server(&options, parts).await.err().unwrap();
    assert_eq!(error.to_string(), "A certificate and private key must be specified with --cert/--cert-key to enable TLS");
}
