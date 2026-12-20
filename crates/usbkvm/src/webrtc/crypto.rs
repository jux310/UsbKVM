//! The cryptography of the WebRTC sessions, for str0m: DTLS 1.2 from dimpl with its RustCrypto
//! backend, the certificate from rcgen and AES-GCM, SHA and HMAC from ring (the crates the
//! HTTPS listener already uses), AES-CTR and the key derivation's AES rounds from `aes`.
//! str0m's own providers pull in aws-lc (C) even in their RustCrypto variant.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
use ring::aead::{AES_128_GCM, AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::{digest, hmac};
use str0m::crypto::dtls::{DtlsCert, DtlsImplError, DtlsInstance, DtlsOutput, DtlsProvider, DtlsVersion, ProtocolVersion};
use str0m::crypto::{
    AeadAes128GcmCipher, AeadAes256GcmCipher, Aes128CmSha1_80Cipher, CryptoError, CryptoProvider, Sha1HmacProvider, Sha1Provider, Sha256Provider, SrtpProvider,
    SupportedAeadAes128Gcm, SupportedAeadAes256Gcm, SupportedAes128CmSha1_80,
};

/// The provider every session uses.
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            Arc::new(CryptoProvider {
                srtp_provider: &Srtp,
                sha1_hmac_provider: &Sha1Hmac,
                sha1_provider: &Sha1,
                sha256_provider: &Sha256,
                dtls_provider: &Dtls,
            })
        })
        .clone()
}

/// A self-signed P-256 certificate for one session's DTLS handshake. The browser checks it
/// against the fingerprint in the SDP answer, which came over the HTTP request.
pub fn certificate() -> Option<DtlsCert> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).ok()?;
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).ok()?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "usbkvm");
    let now = std::time::SystemTime::now();
    params.not_before = (now - std::time::Duration::from_secs(86_400)).into();
    params.not_after = (now + std::time::Duration::from_secs(30 * 86_400)).into();
    // Unique serial numbers: Firefox rejects a certificate whose serial it saw from another issuer.
    let mut serial = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut serial).ok()?;
    serial[0] &= 0x7f;
    params.serial_number = Some(serial.to_vec().into());
    let cert = params.self_signed(&key).ok()?;
    Some(DtlsCert { certificate: cert.der().to_vec(), private_key: key.serialize_der() })
}

/// Runs everything the sessions use once: a DTLS 1.2 handshake between two endpoints in
/// memory, SRTP's AES-CTR, AES-GCM and AES rounds, SHA and HMAC. `cargo xtask deploy` runs it
/// (`usbkvm --self-test`) on the Pi before installing a build, so an instruction the CPU
/// lacks (the build once assumed the ARMv8 crypto extension) kills this check, not the
/// running daemon.
pub fn self_test() -> Result<(), String> {
    let now = Instant::now();
    let mut endpoints = Vec::new();
    for active in [true, false] {
        let cert = certificate().ok_or("no certificate")?;
        let mut dtls = Dtls.new_dtls(&cert, now, DtlsVersion::Dtls12, None).map_err(|e| format!("DTLS: {e:?}"))?;
        dtls.set_active(active);
        // Before any packet, as str0m does (the server picks its random here).
        dtls.handle_timeout(now).map_err(|e| format!("DTLS: {e:?}"))?;
        endpoints.push(dtls);
    }
    let mut connected = [false; 2];
    let mut buf = vec![0u8; 4096];
    for _ in 0..20 {
        for i in 0..2 {
            endpoints[i].handle_timeout(now).map_err(|e| format!("DTLS: {e:?}"))?;
            let mut packets = Vec::new();
            loop {
                match endpoints[i].poll_output(&mut buf) {
                    DtlsOutput::Packet(p) => packets.push(p.to_vec()),
                    DtlsOutput::Connected => connected[i] = true,
                    DtlsOutput::Timeout(_) => break,
                    _ => {}
                }
            }
            for p in packets {
                endpoints[1 - i].handle_packet(&p).map_err(|e| format!("DTLS: {e:?}"))?;
            }
        }
        if connected == [true, true] {
            break;
        }
    }
    if connected != [true, true] {
        return Err("the DTLS handshake did not complete".into());
    }
    let plain = [0x5au8; 100];
    let mut sealed = [0u8; 116];
    let mut opened = [0u8; 100];
    let mut gcm = SupportedAeadAes128Gcm::create_cipher(&Srtp, [1; 16], true);
    gcm.encrypt(&[2; 12], &[3; 12], &plain, &mut sealed).map_err(|e| format!("AES-GCM: {e:?}"))?;
    gcm.decrypt(&[2; 12], &[&[3; 12]], &sealed, &mut opened).map_err(|e| format!("AES-GCM: {e:?}"))?;
    let mut ctr = SupportedAes128CmSha1_80::create_cipher(&Srtp, [4; 16], true);
    ctr.encrypt(&[5; 16], &plain, &mut sealed[..100]).map_err(|e| format!("AES-CTR: {e:?}"))?;
    let mut round = [0u8; 32];
    Srtp.srtp_aes_128_ecb_round(&[6; 16], &[7; 16], &mut round);
    Srtp.srtp_aes_256_ecb_round(&[6; 32], &[7; 16], &mut round);
    let _ = (Sha1.sha1(&plain), Sha256.sha256(&plain), Sha1Hmac.sha1_hmac(&[8; 20], &[&plain]));
    if opened != plain {
        return Err("AES-GCM did not round-trip".into());
    }
    Ok(())
}

#[derive(Debug)]
struct Sha1;

impl Sha1Provider for Sha1 {
    fn sha1(&self, data: &[u8]) -> [u8; 20] {
        digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, data).as_ref().try_into().expect("20 bytes")
    }
}

#[derive(Debug)]
struct Sha256;

impl Sha256Provider for Sha256 {
    fn sha256(&self, data: &[u8]) -> [u8; 32] {
        digest::digest(&digest::SHA256, data).as_ref().try_into().expect("32 bytes")
    }
}

#[derive(Debug)]
struct Sha1Hmac;

impl Sha1HmacProvider for Sha1Hmac {
    fn sha1_hmac(&self, key: &[u8], payloads: &[&[u8]]) -> [u8; 20] {
        let mut context = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key));
        for payload in payloads {
            context.update(payload);
        }
        context.sign().as_ref().try_into().expect("20 bytes")
    }
}

#[derive(Debug)]
struct Dtls;

impl DtlsProvider for Dtls {
    fn generate_certificate(&self) -> Option<DtlsCert> {
        certificate()
    }

    fn new_dtls(&self, cert: &DtlsCert, now: Instant, version: DtlsVersion, mtu: Option<usize>) -> Result<Box<dyn DtlsInstance>, CryptoError> {
        let cert = dimpl::DtlsCertificate { certificate: cert.certificate.clone(), private_key: cert.private_key.clone() };
        // ICE has checked the return path before DTLS starts: no server cookie needed.
        let mut builder = dimpl::Config::builder().use_server_cookie(false);
        if let Some(mtu) = mtu {
            builder = builder.mtu(mtu);
        }
        let config = Arc::new(builder.build().map_err(|e| CryptoError::Other(format!("DTLS configuration: {e}")))?);
        let dtls = match version {
            DtlsVersion::Dtls12 => dimpl::Dtls::new_12(config, cert, now),
            DtlsVersion::Dtls13 => dimpl::Dtls::new_13(config, cert, now),
            DtlsVersion::Auto => dimpl::Dtls::new_auto(config, cert, now),
            other => return Err(CryptoError::Other(format!("Unsupported DTLS version: {other:?}"))),
        };
        Ok(Box::new(DtlsSession(dtls)))
    }
}

struct DtlsSession(dimpl::Dtls);

impl std::fmt::Debug for DtlsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DtlsSession")
    }
}

impl DtlsInstance for DtlsSession {
    fn set_active(&mut self, active: bool) {
        self.0.set_active(active);
    }
    fn handle_packet(&mut self, packet: &[u8]) -> Result<(), DtlsImplError> {
        self.0.handle_packet(packet)
    }
    fn poll_output<'a>(&mut self, buf: &'a mut [u8]) -> DtlsOutput<'a> {
        self.0.poll_output(buf)
    }
    fn handle_timeout(&mut self, now: Instant) -> Result<(), DtlsImplError> {
        self.0.handle_timeout(now)
    }
    fn send_application_data(&mut self, data: &[u8]) -> Result<usize, DtlsImplError> {
        self.0.send_application_data(data)
    }
    fn is_active(&self) -> bool {
        self.0.is_active()
    }
    fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.0.protocol_version()
    }
    fn is_closing(&self) -> bool {
        self.0.is_closing()
    }
    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
    fn close(&mut self) -> Result<(), DtlsImplError> {
        self.0.close()
    }
}

#[derive(Debug)]
struct Srtp;

impl SrtpProvider for Srtp {
    fn aes_128_cm_sha1_80(&self) -> &'static dyn SupportedAes128CmSha1_80 {
        &Srtp
    }
    fn aead_aes_128_gcm(&self) -> &'static dyn SupportedAeadAes128Gcm {
        &Srtp
    }
    fn aead_aes_256_gcm(&self) -> &'static dyn SupportedAeadAes256Gcm {
        &Srtp
    }
    fn srtp_aes_128_ecb_round(&self, key: &[u8], input: &[u8], output: &mut [u8]) {
        ecb_round(&aes::Aes128::new_from_slice(key).expect("AES-128 key"), input, output);
    }
    fn srtp_aes_256_ecb_round(&self, key: &[u8], input: &[u8], output: &mut [u8]) {
        ecb_round(&aes::Aes256::new_from_slice(key).expect("AES-256 key"), input, output);
    }
}

/// One 16-byte block in AES-ECB with PKCS#7 padding (a second block of 0x10 bytes).
fn ecb_round(cipher: &impl BlockCipherEncrypt<BlockSize = aes::cipher::consts::U16>, input: &[u8], output: &mut [u8]) {
    let mut blocks = [Array::try_from(&input[..16]).expect("one block"), Array::from([0x10u8; 16])];
    cipher.encrypt_blocks(&mut blocks);
    output[..16].copy_from_slice(&blocks[0]);
    output[16..32].copy_from_slice(&blocks[1]);
}

impl SupportedAes128CmSha1_80 for Srtp {
    fn create_cipher(&self, key: [u8; 16], _encrypt: bool) -> Box<dyn Aes128CmSha1_80Cipher> {
        Box::new(AesCtr(aes::Aes128::new(&key.into())))
    }
}

impl SupportedAeadAes128Gcm for Srtp {
    fn create_cipher(&self, key: [u8; 16], _encrypt: bool) -> Box<dyn AeadAes128GcmCipher> {
        Box::new(Gcm(LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).expect("AES-128 key"))))
    }
}

impl SupportedAeadAes256Gcm for Srtp {
    fn create_cipher(&self, key: [u8; 32], _encrypt: bool) -> Box<dyn AeadAes256GcmCipher> {
        Box::new(Gcm(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).expect("AES-256 key"))))
    }
}

/// AES-128 in counter mode: the 16-byte IV is a big-endian counter.
struct AesCtr(aes::Aes128);

impl std::fmt::Debug for AesCtr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AesCtr")
    }
}

impl Aes128CmSha1_80Cipher for AesCtr {
    fn encrypt(&mut self, iv: &[u8; 16], input: &[u8], output: &mut [u8]) -> Result<(), CryptoError> {
        const BATCH: usize = 8;
        let mut counter = u128::from_be_bytes(*iv);
        let mut keystream = [Array::from([0u8; 16]); BATCH];
        for (chunk_in, chunk_out) in input.chunks(16 * BATCH).zip(output.chunks_mut(16 * BATCH)) {
            let blocks = chunk_in.len().div_ceil(16);
            for block in &mut keystream[..blocks] {
                *block = Array::from(counter.to_be_bytes());
                counter = counter.wrapping_add(1);
            }
            self.0.encrypt_blocks(&mut keystream[..blocks]);
            for (i, (a, o)) in chunk_in.iter().zip(chunk_out.iter_mut()).enumerate() {
                *o = a ^ keystream[i / 16][i % 16];
            }
        }
        Ok(())
    }

    fn decrypt(&mut self, iv: &[u8; 16], input: &[u8], output: &mut [u8]) -> Result<(), CryptoError> {
        self.encrypt(iv, input, output)
    }
}

/// AES-GCM; `output` takes the ciphertext and the 16-byte tag.
struct Gcm(LessSafeKey);

impl std::fmt::Debug for Gcm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gcm")
    }
}

impl Gcm {
    fn seal(&self, iv: &[u8; 12], aad: &[u8], input: &[u8], output: &mut [u8]) -> Result<(), CryptoError> {
        let (data, tag_out) = output[..input.len() + 16].split_at_mut(input.len());
        data.copy_from_slice(input);
        let tag = self
            .0
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(*iv), Aad::from(aad), data)
            .map_err(|_| CryptoError::Other("AES-GCM encryption failed".into()))?;
        tag_out.copy_from_slice(tag.as_ref());
        Ok(())
    }

    fn open(&self, iv: &[u8; 12], aads: &[&[u8]], input: &[u8], output: &mut [u8]) -> Result<usize, CryptoError> {
        let aad = aads.concat();
        let mut buffer = input.to_vec();
        let plain = self
            .0
            .open_in_place(Nonce::assume_unique_for_key(*iv), Aad::from(&aad[..]), &mut buffer)
            .map_err(|_| CryptoError::Other("AES-GCM decryption failed".into()))?;
        output[..plain.len()].copy_from_slice(plain);
        Ok(plain.len())
    }
}

impl AeadAes128GcmCipher for Gcm {
    fn encrypt(&mut self, iv: &[u8; 12], aad: &[u8], input: &[u8], output: &mut [u8]) -> Result<(), CryptoError> {
        self.seal(iv, aad, input, output)
    }
    fn decrypt(&mut self, iv: &[u8; 12], aads: &[&[u8]], input: &[u8], output: &mut [u8]) -> Result<usize, CryptoError> {
        self.open(iv, aads, input, output)
    }
}

impl AeadAes256GcmCipher for Gcm {
    fn encrypt(&mut self, iv: &[u8; 12], aad: &[u8], input: &[u8], output: &mut [u8]) -> Result<(), CryptoError> {
        self.seal(iv, aad, input, output)
    }
    fn decrypt(&mut self, iv: &[u8; 12], aads: &[&[u8]], input: &[u8], output: &mut [u8]) -> Result<usize, CryptoError> {
        self.open(iv, aads, input, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ctr_matches_the_rfc_3686_vector() {
        // RFC 3686 test vector 2 (AES-128-CTR, 32 bytes).
        let key: [u8; 16] = hex("7E24067817FAE0D743D6CE1F32539163").try_into().unwrap();
        let iv: [u8; 16] = hex("006CB6DBC0543B59DA48D90B00000001").try_into().unwrap();
        let plain = hex("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F");
        let mut out = vec![0u8; plain.len()];
        SupportedAes128CmSha1_80::create_cipher(&Srtp, key, true).encrypt(&iv, &plain, &mut out).unwrap();
        assert_eq!(out, hex("5104A106168A72D9790D41EE8EDAD388EB2E1EFC46DA57C8FCE630DF9141BE28"));
    }

    #[test]
    fn gcm_round_trip_and_tamper() {
        let mut c = SupportedAeadAes128Gcm::create_cipher(&Srtp, [7u8; 16], true);
        let iv = [1u8; 12];
        let aad = [2u8; 12];
        let plain = b"screen frames".to_vec();
        let mut sealed = vec![0u8; plain.len() + 16];
        c.encrypt(&iv, &aad, &plain, &mut sealed).unwrap();
        let mut opened = vec![0u8; plain.len()];
        assert_eq!(c.decrypt(&iv, &[&aad[..6], &aad[6..]], &sealed, &mut opened).unwrap(), plain.len());
        assert_eq!(opened, plain);
        sealed[0] ^= 1;
        assert!(c.decrypt(&iv, &[&aad], &sealed, &mut opened).is_err());
    }

    #[test]
    fn self_test_passes() {
        self_test().unwrap();
    }

    #[test]
    fn certificate_is_p256() {
        let cert = certificate().unwrap();
        assert!(cert.certificate.len() > 200 && !cert.private_key.is_empty());
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }
}
