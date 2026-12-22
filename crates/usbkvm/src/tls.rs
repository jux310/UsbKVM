//! TLS certificate loading and creation (full chain from PEM, or a self-signed one) and the
//! rustls server configuration (TLS 1.2 and 1.3, AEAD suites only with ChaCha20 first, h2 and
//! http/1.1 by ALPN).

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use rustls::CipherSuite;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer};

use crate::cli::TlsVersions;
use crate::logger;

/// A certificate chain (leaf first) and its key.
pub struct CertifiedKey {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
}

impl Clone for CertifiedKey {
    fn clone(&self) -> Self {
        Self { chain: self.chain.clone(), key: self.key.clone_key() }
    }
}

fn is_pem(content: &[u8]) -> bool {
    let start = content.iter().position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n')).unwrap_or(content.len());
    content[start..].starts_with(b"---")
}

fn check_is_der(content: &[u8]) -> Result<()> {
    if content.len() < 32 || content[0] != 0x30 {
        bail!("Certificate and key files must be in PEM or DER format");
    }
    Ok(())
}

/// Loads `--cert` and `--cert-key` (PEM or DER). With `create`, when the certificate and the
/// key (if given) are both missing or empty, first writes a new self-signed P-256 certificate
/// for the host name and `<host name>.local` (valid from yesterday for 10 years) and its key;
/// the key goes to `key_path`, or after the certificate in `cert_path`. A file that holds
/// anything is never replaced.
pub fn load_certificate(cert_path: Option<&Path>, key_path: Option<&Path>, create: bool) -> Result<Option<CertifiedKey>> {
    let Some(cert_path) = cert_path else {
        return Ok(None);
    };

    let empty = |p: &Path| !matches!(std::fs::metadata(p), Ok(m) if m.len() > 0);
    if create && empty(cert_path) && key_path.is_none_or(empty) {
        let (cert_pem, key_pem) = generate_self_signed(&host_name())?;
        write_pem(cert_path, key_path, &cert_pem, &key_pem)?;
    }

    let cert_bytes = std::fs::read(cert_path).with_context(|| format!("Cannot read {}", cert_path.display()))?;
    let chain: Vec<CertificateDer<'static>> = if is_pem(&cert_bytes) {
        CertificateDer::pem_slice_iter(&cert_bytes).collect::<Result<_, _>>().map_err(|e| anyhow!("Invalid PEM in {}: {e:?}", cert_path.display()))?
    } else {
        check_is_der(&cert_bytes)?;
        vec![CertificateDer::from(cert_bytes.clone())]
    };
    if chain.is_empty() {
        bail!("No certificate found in {}", cert_path.display());
    }

    let key = match key_path {
        None => PrivateKeyDer::from_pem_slice(&cert_bytes).map_err(|_| anyhow!("No private key found in {}", cert_path.display()))?,
        Some(path) => {
            let bytes = std::fs::read(path).with_context(|| format!("Cannot read {}", path.display()))?;
            if is_pem(&bytes) {
                PrivateKeyDer::from_pem_slice(&bytes).map_err(|_| anyhow!("No private key found in {}", path.display()))?
            } else {
                check_is_der(&bytes)?;
                der_key(bytes)?
            }
        }
    };

    Ok(Some(CertifiedKey { chain, key }))
}

/// A DER key in PKCS#8, SEC1 (EC) or PKCS#1 (RSA).
fn der_key(bytes: Vec<u8>) -> Result<PrivateKeyDer<'static>> {
    let provider = crypto_provider();
    for key in [
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes.clone())),
        PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(bytes.clone())),
        PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(bytes)),
    ] {
        if provider.key_provider.load_private_key(key.clone_key()).is_ok() {
            return Ok(key);
        }
    }
    bail!("Unsupported private key format")
}

pub fn host_name() -> String {
    gethostname::gethostname().to_string_lossy().into_owned()
}

/// Self-signed P-256 certificate (CN=usbkvm, SANs `host` and `host.local`): (cert PEM, key PEM).
pub fn generate_self_signed(host: &str) -> Result<(String, String)> {
    logger::debug(|| "Generating HTTPS certificate ...".to_owned());
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let mut params = rcgen::CertificateParams::new(vec![host.to_owned(), format!("{host}.local")])?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "usbkvm");
    let now = std::time::SystemTime::now();
    params.not_before = (now - std::time::Duration::from_secs(86_400)).into();
    params.not_after = (now + std::time::Duration::from_secs(10 * 365 * 86_400 + 2 * 86_400)).into();
    let cert = params.self_signed(&key)?;
    Ok((cert.pem() + "\n", key.serialize_pem() + "\n"))
}

/// Writes `content` to `<path>.tmp` and syncs it; [`std::fs::rename`] then puts it in place,
/// so a power cut leaves no half-written file.
fn write_tmp(path: &Path, content: &str, private: bool) -> Result<std::path::PathBuf> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(&tmp).with_context(|| format!("Cannot create {}", tmp.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(tmp)
}

fn rename(tmp: &Path, path: &Path) -> Result<()> {
    std::fs::rename(tmp, path).with_context(|| format!("Cannot create {}", path.display()))
}

/// Both files are written and synced before either is renamed into place.
fn write_pem(cert_path: &Path, key_path: Option<&Path>, cert_pem: &str, key_pem: &str) -> Result<()> {
    match key_path {
        None => {
            logger::debug(|| format!("Creating PEM certificate+key file: {}", cert_path.display()));
            rename(&write_tmp(cert_path, &format!("{cert_pem}{key_pem}"), true)?, cert_path)
        }
        Some(key_path) => {
            logger::debug(|| format!("Creating PEM key file {} and certificate file {}", key_path.display(), cert_path.display()));
            let key_tmp = write_tmp(key_path, key_pem, true)?;
            let cert_tmp = write_tmp(cert_path, cert_pem, false)?;
            rename(&key_tmp, key_path)?;
            rename(&cert_tmp, cert_path)
        }
    }
}

/// The cryptography of every TLS connection: ring. rustls deprecates it only for lacking
/// post-quantum key exchange; its replacement, aws-lc, is a C library built with cmake.
#[allow(deprecated)]
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Server config for one listener's TLS versions.
pub fn server_config(cert: &CertifiedKey, versions: TlsVersions) -> Result<Arc<rustls::ServerConfig>> {
    let mut protocol_versions: Vec<&'static rustls::SupportedProtocolVersion> = Vec::new();
    if versions.tls13 {
        protocol_versions.push(&rustls::version::TLS13);
    }
    if versions.tls12 {
        protocol_versions.push(&rustls::version::TLS12);
    }
    // The Pi Zero 2 W's CPU has no AES instructions, so ChaCha20 costs it less than AES-GCM,
    // which browsers on computers that do have them ask for first.
    let mut provider = crypto_provider();
    provider.cipher_suites.sort_by_key(|s| {
        !matches!(
            s.suite(),
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
                | CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
                | CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
        )
    });
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&protocol_versions)?
        .with_no_client_auth()
        .with_single_cert(cert.chain.clone(), cert.key.clone_key())
        .context("The TLS certificate does not match its key")?;
    config.ignore_client_order = true;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("usbkvm-tls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_cert_and_key_files() {
        let dir = temp_dir("pair");
        let cert = dir.join("etc/cert.pem");
        let key = dir.join("etc/key.pem");
        let loaded = load_certificate(Some(&cert), Some(&key), true).unwrap().unwrap();
        assert_eq!(loaded.chain.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Not recreated on the next start.
        let before = std::fs::read(&cert).unwrap();
        load_certificate(Some(&cert), Some(&key), true).unwrap().unwrap();
        assert_eq!(before, std::fs::read(&cert).unwrap());
        server_config(&loaded, TlsVersions { tls12: true, tls13: true }).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_over_empty_files_and_never_replaces_a_real_one() {
        let dir = temp_dir("interrupted");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::create_dir_all(&dir).unwrap();
        // Empty files (a crash before the first write reached the disk) are created again.
        std::fs::write(&cert, "").unwrap();
        std::fs::write(&key, "").unwrap();
        let loaded = load_certificate(Some(&cert), Some(&key), true).unwrap().unwrap();
        server_config(&loaded, TlsVersions { tls12: true, tls13: true }).unwrap();
        assert!(!dir.join("cert.pem.tmp").exists() && !dir.join("key.pem.tmp").exists());
        // A real key without its certificate is an error, not overwritten.
        std::fs::remove_file(&cert).unwrap();
        let before = std::fs::read(&key).unwrap();
        assert!(load_certificate(Some(&cert), Some(&key), true).is_err());
        assert_eq!(before, std::fs::read(&key).unwrap());
        assert!(!cert.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_combined_file_and_reads_der() {
        let dir = temp_dir("combined");
        let cert = dir.join("both.pem");
        let loaded = load_certificate(Some(&cert), None, true).unwrap().unwrap();
        let text = std::fs::read_to_string(&cert).unwrap();
        assert!(text.contains("BEGIN CERTIFICATE") && text.contains("PRIVATE KEY"));

        let der = dir.join("cert.der");
        let key_der = dir.join("key.der");
        std::fs::write(&der, loaded.chain[0].as_ref()).unwrap();
        std::fs::write(&key_der, loaded.key.secret_der()).unwrap();
        let again = load_certificate(Some(&der), Some(&key_der), false).unwrap().unwrap();
        assert_eq!(again.chain[0], loaded.chain[0]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_cert_without_create_fails() {
        let dir = temp_dir("missing");
        assert!(load_certificate(Some(&dir.join("nope.pem")), None, false).is_err());
        assert!(load_certificate(None, None, true).unwrap().is_none());
    }

    #[test]
    fn self_signed_names() {
        let (cert_pem, _) = generate_self_signed("pi").unwrap();
        let der = CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap();
        let text = String::from_utf8_lossy(der.as_ref()).into_owned();
        assert!(text.contains("pi.local") && text.contains("usbkvm"));
    }
}
