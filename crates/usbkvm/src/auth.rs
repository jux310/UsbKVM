//! The optional password of the web UI and the APIs. There is none until one is set from the
//! web UI; it is kept in `--password-file` as a salted PBKDF2-SHA256 hash. The file is
//! checked on every request: deleting it removes the password, and replacing it takes
//! effect, without a restart.
//!
//! A request passes with a session cookie, which the web UI's lock screen gets from
//! [`Auth::login`], or with HTTP Basic (any user name), which the MCP server and other
//! clients send. Sessions live in memory: a restart, a new password or a changed file ends
//! them all.
//!
//! A screen stream keeps the [`Grant`] that let it in and ends once [`Auth::still_allows`]
//! says it no longer would.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::rand::SecureRandom;
use sha2::{Digest, Sha256};

use crate::logger;

const ITERATIONS: u32 = 100_000;
const SALT_BYTES: usize = 16;
const HASH_BYTES: usize = 32;
/// Header digests that passed, so only the first request with a password pays for PBKDF2.
const ACCEPTED_MAX: usize = 16;
/// Header digests that failed, so a tab still sending an old password costs no PBKDF2.
const REJECTED_MAX: usize = 32;
/// After a wrong password, a new one from the same address waits this long before it is
/// checked, doubled for each failure in a row (up to MAX_BACKOFF).
const FAILURE_DELAY: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(8);
const TRACKED_ADDRESSES: usize = 64;
/// Failures from one IPv6 /64 that are free of its shared backoff: a host can take new
/// addresses in its /64 at will, but every device on the LAN shares it too.
const PREFIX_FREE_FAILURES: u32 = 8;
/// A failure this old no longer counts.
const FAILURE_MEMORY: Duration = Duration::from_secs(15 * 60);
/// Sessions kept at once (the oldest goes first) and how long one lasts.
const SESSIONS_MAX: usize = 32;
pub const SESSION_LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);
const SESSION_BYTES: usize = 32;
pub const MIN_LENGTH: usize = 8;
pub const MAX_LENGTH: usize = 128;

#[derive(Debug)]
pub struct WrongPassword;

/// What let a request in, so a long response (the screen streams) can end once it no longer
/// would: see [`Auth::still_allows`].
#[derive(Clone, Debug)]
pub enum Grant {
    /// No password was set.
    Open,
    /// The digest of a session token.
    Session([u8; 32]),
    /// HTTP Basic with the password whose stored hash this is.
    Password(Vec<u8>),
}

#[derive(Clone)]
enum Stored {
    None,
    Hash {
        iterations: NonZeroU32,
        salt: Vec<u8>,
        hash: Vec<u8>,
    },
    /// The file could not be read: nothing passes until a working file is in place (the
    /// daemon does not exit, since every start re-plugs the USB device).
    Unreadable,
}

pub struct Auth {
    file: Option<PathBuf>,
    state: Mutex<State>,
    /// Failures in a row and the time of the last one, per client address (and per IPv6
    /// /64, see [`prefix_key`]).
    failures: Arc<Mutex<HashMap<IpAddr, (u32, Instant)>>>,
    /// Held by a check until its hash is done, even when its request goes away first.
    check_lock: Arc<tokio::sync::Mutex<()>>,
    /// Password changes, one at a time.
    set_lock: tokio::sync::Mutex<()>,
}

struct State {
    stored: Stored,
    /// Header digests that passed or failed against `stored`.
    accepted: Vec<[u8; 32]>,
    rejected: Vec<[u8; 32]>,
    /// Digests of the session tokens given out for `stored`, with when each was made.
    sessions: Vec<([u8; 32], Instant)>,
    /// The file's identity when it was read.
    file_id: Option<FileId>,
}

impl State {
    fn new(stored: Stored, file_id: Option<FileId>) -> State {
        State { stored, accepted: Vec::new(), rejected: Vec::new(), sessions: Vec::new(), file_id }
    }
}

fn remember(list: &mut Vec<[u8; 32]>, digest: [u8; 32], max: usize) {
    if list.len() >= max {
        list.remove(0);
    }
    list.push(digest);
}

/// Size, modification time and inode: a change means the file was replaced or edited.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId(u64, Option<std::time::SystemTime>, u64);

fn file_id(path: &std::path::Path) -> Option<FileId> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0;
    Some(FileId(meta.len(), meta.modified().ok(), ino))
}

fn read_stored(file: Option<&std::path::Path>) -> Stored {
    match file {
        None => Stored::None,
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => parse(&text).unwrap_or_else(|| {
                logger::error(&format!("{}: not a password hash; every request is refused until it is fixed or deleted", path.display()));
                Stored::Unreadable
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Stored::None,
            Err(e) => {
                logger::error(&format!("{}: {e}; every request is refused until it can be read", path.display()));
                Stored::Unreadable
            }
        },
    }
}

impl Auth {
    pub fn load(file: Option<PathBuf>) -> Auth {
        let id = file.as_deref().and_then(file_id);
        let stored = read_stored(file.as_deref());
        Auth {
            file,
            state: Mutex::new(State::new(stored, id)),
            failures: Arc::new(Mutex::new(HashMap::new())),
            check_lock: Arc::new(tokio::sync::Mutex::new(())),
            set_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Whether a password can be set (`--password-file` given).
    pub fn available(&self) -> bool {
        self.file.is_some()
    }

    pub fn enabled(&self) -> bool {
        !matches!(self.stored(), Stored::None)
    }

    /// The stored password, read again first if the file changed (one `stat` per call).
    fn stored(&self) -> Stored {
        // Locked before the `stat`: one from before a new password would make that password's
        // state, and the session of the browser that set it, look out of date.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.file.as_deref().and_then(file_id);
        if self.file.is_some() && id != state.file_id {
            *state = State::new(read_stored(self.file.as_deref()), id);
        }
        state.stored.clone()
    }

    /// Whether a request may pass: with a valid `session` token or this `Authorization`
    /// header. `client` is the address it came from (see [`Auth::verify`]).
    #[cfg(test)]
    pub async fn check(&self, authorization: Option<&[u8]>, session: Option<&str>, client: Option<IpAddr>) -> bool {
        self.grant(authorization, session, client).await.is_some()
    }

    /// What lets a request pass, if anything: no password, a valid `session` token or this
    /// `Authorization` header. `client` is the address it came from (see [`Auth::verify`]).
    pub async fn grant(&self, authorization: Option<&[u8]>, session: Option<&str>, client: Option<IpAddr>) -> Option<Grant> {
        let hash = match self.stored() {
            Stored::None => return Some(Grant::Open),
            Stored::Unreadable => return None,
            Stored::Hash { hash, .. } => hash,
        };
        if let Some(token) = session {
            let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            if self.session_valid(&digest) {
                return Some(Grant::Session(digest));
            }
        }
        let password = basic_password(authorization?)?;
        // `verify` fails when the password changes while it checks, so `hash` is the one
        // this header matched.
        self.verify(Sha256::digest(authorization?).into(), password, client).await.then_some(Grant::Password(hash))
    }

    /// Whether what let a request in still would: not after the lock button ends its
    /// session, or a password is set, changed or removed (the file too), or the session
    /// expires.
    pub fn still_allows(&self, grant: &Grant) -> bool {
        match (self.stored(), grant) {
            (Stored::None, Grant::Open) => true,
            (Stored::Hash { .. }, Grant::Session(digest)) => self.session_valid(digest),
            (Stored::Hash { hash, .. }, Grant::Password(granted)) => hash == *granted,
            _ => false,
        }
    }

    /// Checks a password from the lock screen: a new session token when it is right, no
    /// token when no password is set (any passes).
    pub async fn login(&self, password: &str, client: Option<IpAddr>) -> Result<Option<String>, WrongPassword> {
        match self.stored() {
            Stored::None => Ok(None),
            Stored::Unreadable => Err(WrongPassword),
            Stored::Hash { hash, .. } => {
                let digest: [u8; 32] = Sha256::new().chain_update(b"login\0").chain_update(password.as_bytes()).finalize().into();
                if !self.verify(digest, password.to_owned(), client).await {
                    return Err(WrongPassword);
                }
                // Not for a password set while this one was checked.
                self.session_for(Some(&hash)).ok_or(WrongPassword).map(Some)
            }
        }
    }

    /// A new session for the current password, if one is set.
    pub fn new_session(&self) -> Option<String> {
        self.session_for(None)
    }

    /// A new session, if a password is set (and it is `expected`, when given).
    fn session_for(&self, expected: Option<&[u8]>) -> Option<String> {
        let mut token = [0u8; SESSION_BYTES];
        ring::rand::SystemRandom::new().fill(&mut token).ok()?;
        let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &state.stored {
            Stored::Hash { hash, .. } if expected.is_none_or(|e| e == &hash[..]) => {}
            _ => return None,
        }
        state.sessions.retain(|(_, at)| at.elapsed() < SESSION_LIFETIME);
        if state.sessions.len() >= SESSIONS_MAX {
            state.sessions.remove(0);
        }
        state.sessions.push((digest, Instant::now()));
        Some(token)
    }

    pub fn end_session(&self, token: &str) {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.state.lock().unwrap_or_else(|e| e.into_inner()).sessions.retain(|(d, _)| *d != digest);
    }

    fn session_valid(&self, digest: &[u8; 32]) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sessions.iter().any(|(d, at)| d == digest && at.elapsed() < SESSION_LIFETIME)
    }

    /// Whether `password` is the stored one; `digest` identifies the attempt for the
    /// passed and failed lists. After a wrong password, a new one from `client` waits out a
    /// backoff before it is checked, and checks run one at a time, so many guesses at once
    /// wait their turn too. An attempt that already passed or failed is answered from
    /// memory, without a new hash.
    async fn verify(&self, digest: [u8; 32], password: String, client: Option<IpAddr>) -> bool {
        let (iterations, salt, hash) = match self.stored() {
            Stored::None => return true,
            Stored::Unreadable => return false,
            Stored::Hash { iterations, salt, hash } => (iterations, salt, hash),
        };
        let client = client.map(address_key);
        loop {
            if let Some(known) = self.known(&digest) {
                return known;
            }
            if let Some(wait) = client.and_then(|ip| self.backoff(ip)) {
                tokio::time::sleep(wait).await;
                continue;
            }
            let one_at_a_time = self.check_lock.clone().lock_owned().await;
            // Another check may have decided this header, or failed for this address, while
            // this one waited for the lock.
            if let Some(known) = self.known(&digest) {
                return known;
            }
            if client.and_then(|ip| self.backoff(ip)).is_some() {
                drop(one_at_a_time);
                continue;
            }
            let (salt, expected, password) = (salt.clone(), hash.clone(), password.clone());
            let failures = self.failures.clone();
            // The lock and the failure go with the hash, not with the request: a client that
            // drops its requests mid-check must not get more hashes running at once, or
            // guesses that leave no failure behind.
            let ok = tokio::task::spawn_blocking(move || {
                let ok = ring::pbkdf2::verify(ring::pbkdf2::PBKDF2_HMAC_SHA256, iterations, &salt, password.as_bytes(), &expected).is_ok();
                if let Some(ip) = client {
                    let mut failures = failures.lock().unwrap_or_else(|e| e.into_inner());
                    if ok {
                        failures.remove(&ip);
                    } else {
                        note_failure(&mut failures, ip);
                    }
                }
                drop(one_at_a_time);
                ok
            })
            .await
            .unwrap_or(false);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // The password may have changed while this one was checked: then it fails.
            if !matches!(&state.stored, Stored::Hash { hash: current, .. } if *current == hash) {
                return false;
            }
            remember(if ok { &mut state.accepted } else { &mut state.rejected }, digest, if ok { ACCEPTED_MAX } else { REJECTED_MAX });
            return ok;
        }
    }

    /// The answer for a header that already passed or failed against the current password.
    fn known(&self, digest: &[u8; 32]) -> Option<bool> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.accepted.contains(digest) {
            Some(true)
        } else if state.rejected.contains(digest) {
            Some(false)
        } else {
            None
        }
    }

    /// How long `ip` still has to wait after its last failure (or its /64's), if at all.
    fn backoff(&self, ip: IpAddr) -> Option<Duration> {
        let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let wait = |key: IpAddr, free: u32| {
            let (count, at) = failures.get(&key).filter(|(_, at)| at.elapsed() < FAILURE_MEMORY)?;
            let count = count.checked_sub(free).filter(|c| *c > 0)?;
            let delay = FAILURE_DELAY.saturating_mul(1 << (count - 1).min(4)).min(MAX_BACKOFF);
            delay.checked_sub(at.elapsed())
        };
        let prefix = prefix_key(ip).and_then(|p| wait(p, PREFIX_FREE_FAILURES));
        wait(ip, 0).into_iter().chain(prefix).max()
    }

    /// Sets the password, or removes it with `None`.
    pub async fn set(&self, password: Option<String>) -> io::Result<()> {
        let Some(path) = self.file.clone() else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "no --password-file"));
        };
        // The file and the state in memory change together.
        let _one = self.set_lock.lock().await;
        let stored = match password {
            None => {
                match tokio::fs::remove_file(&path).await {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
                Stored::None
            }
            Some(password) => {
                let (line, stored) = tokio::task::spawn_blocking(move || hash(&password)).await.map_err(io::Error::other)??;
                write_private(path, line).await?;
                stored
            }
        };
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = State::new(stored, self.file.as_deref().and_then(file_id));
        Ok(())
    }
}

fn note_failure(failures: &mut HashMap<IpAddr, (u32, Instant)>, ip: IpAddr) {
    for key in std::iter::once(ip).chain(prefix_key(ip)) {
        if failures.len() >= TRACKED_ADDRESSES && !failures.contains_key(&key) {
            let oldest = failures.iter().min_by_key(|(_, (_, at))| *at).map(|(ip, _)| *ip);
            if let Some(oldest) = oldest {
                failures.remove(&oldest);
            }
        }
        let entry = failures.entry(key).or_insert((0, Instant::now()));
        let count = if entry.1.elapsed() < FAILURE_MEMORY { entry.0 } else { 0 };
        *entry = (count.saturating_add(1), Instant::now());
    }
}

/// The /64 of an IPv6 address (`ip` is canonical, so not IPv4-mapped), where failures past
/// [`PREFIX_FREE_FAILURES`] slow every address of it.
fn prefix_key(ip: IpAddr) -> Option<IpAddr> {
    match ip {
        IpAddr::V6(v6) => {
            let bits = u128::from(v6) & !((1u128 << 64) - 1);
            // Not a client address: kept apart from the addresses themselves.
            (bits != u128::from(v6)).then(|| IpAddr::V6(bits.into()))
        }
        IpAddr::V4(_) => None,
    }
}

fn hash(password: &str) -> io::Result<(String, Stored)> {
    let mut salt = vec![0u8; SALT_BYTES];
    ring::rand::SystemRandom::new().fill(&mut salt).map_err(|_| io::Error::other("no random numbers"))?;
    let iterations = NonZeroU32::new(ITERATIONS).unwrap();
    let mut hash = vec![0u8; HASH_BYTES];
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, iterations, &salt, password.as_bytes(), &mut hash);
    let line = format!("pbkdf2-sha256${ITERATIONS}${}${}\n", STANDARD.encode(&salt), STANDARD.encode(&hash));
    Ok((line, Stored::Hash { iterations, salt, hash }))
}

fn parse(text: &str) -> Option<Stored> {
    let mut parts = text.trim().split('$');
    if parts.next()? != "pbkdf2-sha256" {
        return None;
    }
    let iterations = NonZeroU32::new(parts.next()?.parse().ok()?)?;
    let salt = STANDARD.decode(parts.next()?).ok()?;
    let hash = STANDARD.decode(parts.next()?).ok()?;
    (parts.next().is_none() && !salt.is_empty() && hash.len() == HASH_BYTES).then_some(Stored::Hash { iterations, salt, hash })
}

/// The password of `Basic <base64(user:password)>`.
fn basic_password(header: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(header).ok()?.trim();
    let (scheme, encoded) = text.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    Some(decoded.split_once(':')?.1.to_owned())
}

/// Writes the file readable by its owner only, replacing the old one at once.
async fn write_private(path: PathBuf, content: String) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        // A new file of its own: never one already there, with its mode, or a link.
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    })
    .await
    .map_err(io::Error::other)?
}

/// Why a new password is not acceptable.
pub fn validate(password: &str) -> Option<String> {
    let length = password.chars().count();
    if !(MIN_LENGTH..=MAX_LENGTH).contains(&length) {
        return Some(format!("The password needs {MIN_LENGTH} to {MAX_LENGTH} characters"));
    }
    if password.chars().any(char::is_control) {
        return Some("The password cannot have control characters".into());
    }
    None
}

/// The address failures count against, IPv4-mapped IPv6 as IPv4. Not only its IPv6 prefix:
/// every device on the LAN shares its /64 (and `fe80::/64`), so one wrong guess would slow
/// all of them; the /64 slows down after [`PREFIX_FREE_FAILURES`] (a host rotating
/// addresses), and checks run one at a time (`check_lock`).
fn address_key(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic(user_password: &str) -> Vec<u8> {
        format!("Basic {}", STANDARD.encode(user_password)).into_bytes()
    }

    #[tokio::test]
    async fn set_check_and_remove() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password");
        let auth = Auth::load(Some(file.clone()));
        assert!(auth.available() && !auth.enabled());
        assert!(auth.check(None, None, None).await);

        auth.set(Some("secret word".into())).await.unwrap();
        assert!(auth.enabled());
        assert!(!auth.check(None, None, None).await);
        assert!(!auth.check(Some(&basic("x:otra")), None, None).await);
        assert!(auth.check(Some(&basic("x:secret word")), None, None).await);
        assert!(auth.check(Some(&basic(":secret word")), None, None).await, "any user name");
        assert!(auth.check(Some(&basic("x:secret word")), None, None).await, "cached");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // A new start reads it back.
        let again = Auth::load(Some(file.clone()));
        assert!(again.check(Some(&basic("y:secret word")), None, None).await);
        assert!(!again.check(Some(&basic("y:secret")), None, None).await);

        auth.set(None).await.unwrap();
        assert!(!auth.enabled() && !file.exists());
        assert!(auth.check(None, None, None).await);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_file_is_read_again_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password");
        let auth = Auth::load(Some(file.clone()));
        auth.set(Some("primera".into())).await.unwrap();
        assert!(auth.check(Some(&basic("x:primera")), None, None).await);
        // Deleting the file removes the password at once (cached logins included).
        std::fs::remove_file(&file).unwrap();
        assert!(!auth.enabled());
        assert!(auth.check(None, None, None).await);
        // A file put in place by hand (another daemon's, a backup) takes effect too.
        let other = Auth::load(Some(dir.join("other")));
        other.set(Some("segunda".into())).await.unwrap();
        std::fs::copy(dir.join("other"), &file).unwrap();
        assert!(!auth.check(Some(&basic("x:primera")), None, None).await);
        assert!(auth.check(Some(&basic("x:segunda")), None, None).await);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn wrong_guesses_slow_down_their_address_only() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = Auth::load(Some(dir.join("password")));
        auth.set(Some("right".into())).await.unwrap();
        let attacker: Option<IpAddr> = Some("192.168.1.66".parse().unwrap());
        let user: Option<IpAddr> = Some("192.168.1.10".parse().unwrap());
        assert!(!auth.check(Some(&basic("x:uno")), None, attacker).await);
        // The next new guess from that address waits out the backoff.
        let start = Instant::now();
        assert!(!auth.check(Some(&basic("x:dos")), None, attacker).await);
        assert!(start.elapsed() >= FAILURE_DELAY - Duration::from_millis(50), "{:?}", start.elapsed());
        // A repeated wrong header is answered from memory (no hash, no wait), although the
        // attacker's backoff runs; checked right away, before anything slow.
        assert!(attacker.and_then(|ip| auth.backoff(ip)).is_some());
        assert_eq!(futures_util::FutureExt::now_or_never(auth.check(Some(&basic("x:uno")), None, attacker)), Some(false));
        // Another address is not slowed: no backoff to wait out (the hash itself takes what
        // the machine needs).
        assert!(user.and_then(|ip| auth.backoff(ip)).is_none());
        assert!(auth.check(Some(&basic("x:right")), None, user).await);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn guesses_sent_at_once_still_wait_their_backoff() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = std::sync::Arc::new(Auth::load(Some(dir.join("password"))));
        auth.set(Some("right".into())).await.unwrap();
        let attacker: Option<IpAddr> = Some("2001:db8::1".parse().unwrap());
        assert!(!auth.check(Some(&basic("x:uno")), None, attacker).await);
        // Two more guesses at once from it: one waits 0.5 s, fails, and the other then
        // waits 1 s more.
        let start = Instant::now();
        let (a, b) = (auth.clone(), auth.clone());
        let (r1, r2) =
            tokio::join!(
                async move { a.check(Some(&basic("x:dos")), None, attacker).await },
                async move { b.check(Some(&basic("x:tres")), None, attacker).await }
            );
        assert!(!r1 && !r2);
        assert!(start.elapsed() >= Duration::from_millis(1400), "{:?}", start.elapsed());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn ipv6_neighbours_do_not_share_a_backoff() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = Auth::load(Some(dir.join("password")));
        auth.set(Some("secreto123".into())).await.unwrap();
        let attacker: Option<IpAddr> = Some("fe80::1".parse().unwrap());
        assert!(!auth.check(Some(&basic("x:uno")), None, attacker).await);
        assert!(attacker.and_then(|ip| auth.backoff(ip)).is_some());
        let neighbour: IpAddr = "fe80::2".parse().unwrap();
        assert!(auth.backoff(neighbour).is_none(), "fe80::2 does not wait for fe80::1");
        assert!(auth.check(Some(&basic("x:secreto123")), None, Some(neighbour)).await);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn new_addresses_in_one_ipv6_prefix_slow_down_too() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = Auth::load(Some(dir.join("password")));
        auth.set(Some("secreto123".into())).await.unwrap();
        // One guess from each new address of the /64: free up to PREFIX_FREE_FAILURES.
        for i in 0..PREFIX_FREE_FAILURES {
            let ip: IpAddr = format!("2001:db8::{:x}", i + 1).parse().unwrap();
            assert!(!auth.check(Some(&basic(&format!("x:guess{i}"))), None, Some(ip)).await);
        }
        assert!(auth.backoff("2001:db8::ffff".parse().unwrap()).is_none());
        assert!(!auth.check(Some(&basic("x:one more")), None, Some("2001:db8::fffe".parse().unwrap())).await);
        assert!(auth.backoff("2001:db8::ffff".parse().unwrap()).is_some(), "the /64 waits now");
        assert!(auth.backoff("2001:db9::1".parse().unwrap()).is_none(), "another /64 does not");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_check_dropped_midway_still_counts() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = std::sync::Arc::new(Auth::load(Some(dir.join("password"))));
        auth.set(Some("right".into())).await.unwrap();
        let attacker: IpAddr = "192.168.1.66".parse().unwrap();
        // Dropped while its hash runs: the hash keeps the lock, and its failure is recorded.
        let a = auth.clone();
        let dropped = tokio::time::timeout(Duration::from_millis(1), async move { a.check(Some(&basic("x:uno")), None, Some(attacker)).await }).await;
        assert!(dropped.is_err(), "the check took less than 1 ms");
        let _ = auth.check_lock.lock().await;
        assert!(auth.backoff(attacker).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_password_changed_during_a_login_gives_no_session() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = std::sync::Arc::new(Auth::load(Some(dir.join("password"))));
        auth.set(Some("vieja".into())).await.unwrap();
        let (_, new) = hash("changed").unwrap();
        let a = auth.clone();
        let login = tokio::spawn(async move { a.login("vieja", None).await });
        // While the old password's hash runs (the lock is the check's), the new one takes
        // over, as at the end of `set`.
        while auth.check_lock.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        *auth.state.lock().unwrap() = State::new(new, None);
        assert!(login.await.unwrap().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_request_during_a_password_change_keeps_the_new_session() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password");
        let auth = Auth::load(Some(file.clone()));
        let (line, new) = hash("changed").unwrap();
        let session = [7; 32];
        std::thread::scope(|scope| {
            // Another request, while the new file and its state take over (as at the end of
            // `set`) and the browser that sent it gets its session.
            let mut state = auth.state.lock().unwrap();
            let request = scope.spawn(|| auth.enabled());
            std::thread::sleep(Duration::from_millis(50));
            std::fs::write(&file, line).unwrap();
            *state = State::new(new, file_id(&file));
            state.sessions.push((session, Instant::now()));
            drop(state);
            assert!(request.join().unwrap());
        });
        assert!(auth.session_valid(&session));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mapped_ipv4_counts_as_ipv4() {
        assert_eq!(address_key("::ffff:192.168.1.5".parse().unwrap()), "192.168.1.5".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn a_broken_file_refuses_everything() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password");
        std::fs::write(&file, "nonsense").unwrap();
        let auth = Auth::load(Some(file));
        assert!(auth.enabled());
        assert!(!auth.check(None, None, None).await);
        assert!(!auth.check(Some(&basic("x:nonsense")), None, None).await);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn sessions_from_the_lock_screen() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password");
        let auth = Auth::load(Some(file.clone()));
        auth.set(Some("right".into())).await.unwrap();
        assert!(auth.login("otra", None).await.is_err());
        let token = auth.login("right", None).await.unwrap().unwrap();
        assert!(auth.check(None, Some(&token), None).await);
        assert!(!auth.check(None, Some("not-a-session"), None).await);
        auth.end_session(&token);
        assert!(!auth.check(None, Some(&token), None).await);
        // A new password ends every session.
        let token = auth.login("right", None).await.unwrap().unwrap();
        auth.set(Some("changed".into())).await.unwrap();
        assert!(!auth.check(None, Some(&token), None).await);
        // So does a file changed by hand.
        let token = auth.login("changed", None).await.unwrap().unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(auth.check(None, None, None).await, "no password");
        auth.set(Some("changed".into())).await.unwrap();
        assert!(!auth.check(None, Some(&token), None).await);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn what_let_a_stream_in_stops_letting_it_in() {
        let dir = std::env::temp_dir().join(format!("usbkvm-auth-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = Auth::load(Some(dir.join("password")));
        let open = auth.grant(None, None, None).await.unwrap();
        assert!(auth.still_allows(&open));
        auth.set(Some("right".into())).await.unwrap();
        assert!(!auth.still_allows(&open), "a password was set");

        let token = auth.login("right", None).await.unwrap().unwrap();
        let session = auth.grant(None, Some(&token), None).await.unwrap();
        let by_header = auth.grant(Some(&basic("x:right")), None, None).await.unwrap();
        assert!(auth.still_allows(&session) && auth.still_allows(&by_header));
        auth.end_session(&token);
        assert!(!auth.still_allows(&session), "the lock button");
        assert!(auth.still_allows(&by_header));
        auth.set(Some("right".into())).await.unwrap();
        assert!(!auth.still_allows(&by_header), "the password was set again");
        let by_header = auth.grant(Some(&basic("x:right")), None, None).await.unwrap();
        auth.set(None).await.unwrap();
        assert!(!auth.still_allows(&by_header), "the password was removed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rules() {
        assert!(validate("abcdefg").is_some());
        assert!(validate("abcdefgh").is_none());
        assert!(validate("abcd\nefgh").is_some());
        assert_eq!(basic_password(b"Basic eDp5"), Some("y".into()));
        assert_eq!(basic_password(b"Bearer eDp5"), None);
        assert!(!Auth::load(None).available());
    }
}
