//! Restart in place (`systemctl reload usbkvm`, SIGUSR2): the daemon runs its binary again
//! (the new build, after a deploy) in the same process with `execve`, and hands it the open
//! FunctionFS files, the DisplayLink state, the HID reports the host holds, the keyboard LEDs
//! it set and whether agents are paused. The function stays bound, so the host never sees the
//! device unplugged: a stop and start of the service is a re-plug, which makes Windows
//! rearrange its displays and, done in quick succession, hung its DisplayLink driver.
//!
//! Nothing the host sends is lost while it sends: the exec happens with no bulk read queued or
//! unread. The receive loop, after a transfer that ended on a frame sync (the host pauses
//! there), or at once while the host has the function disabled:
//! 1. stops queueing reads and applies the transfers of those still queued as they complete
//!    (a disabled function completes them at once); with no read queued the controller NAKs
//!    what the host sends, and the host sends it again once the next process queues reads.
//!    A host with nothing to draw sends nothing (Windows with a still screen), so after
//!    [`SILENCE`] without a transfer it goes on with the reads still queued and empty: the
//!    exec cancels them. This is best effort, not lossless: right before the exec it takes
//!    any read completed meanwhile (and then starts over), so only a transfer the host
//!    sends in the microseconds between that last look and the cancel is lost, in whole or
//!    in part (only the first queued read is armed in the controller), or one the host
//!    left unfinished for longer than the silence (the armed read may hold packets of it
//!    without a completion). A part leaves the
//!    rest as the next process's first transfer, which fails to decode: that process then
//!    re-plugs the USB device so the host redraws everything (what every restart did
//!    before), unless the device was re-plugged less than 5 minutes ago. A whole small
//!    update cannot be noticed: its area stays as it was until the host draws there again;
//! 2. freezes the HID controller (no report until the exec; none may be half sent, and an
//!    agent must have released what it holds);
//! 3. takes the ep0 lock (no control request half answered) and [`HANDOVER`] (no signal is
//!    taken from now on: one sent meanwhile stays pending for the next process), checks that
//!    the daemon is not stopping, and reads the FunctionFS state;
//! 4. writes [`FORMAT`], the held HID reports, the LEDs and the pause, the part of a command
//!    the decoder carries (the next process decodes it first) and `Device::save_state`
//!    (about 16 MiB) to a memfd;
//! 5. takes [`crate::SPAWN_LOCK`] for writing (no child process may inherit the files),
//!    clears close-on-exec on the memfd, ep0 and ep1 and execs with [`ENV`] naming them.
//!    The signals stay blocked through it (every thread blocks them, see `crate::signals`).
//!
//! If the host keeps drawing without ending a frame and pausing for [`WAIT`], a HID batch or a
//! capture keeps running, the daemon is stopping, or the exec fails, the daemon queues its
//! reads again, carries on as it was and logs why. Either way it writes the outcome to
//! [`STATUS`], which `usbkvm --reload` (the unit's ExecReload) waits for.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use usbg::aio::{BulkReader, DL_QUEUED_READS};
use usbg::ffs::FfsState;

use super::{UsbState, host_gone};
use crate::app::{App, Hooks, KEPT_LEN};
use crate::backend::StopToken;
use crate::hid::HELD_LEN;
use crate::logger;
use crate::pipeline::{Decoder, Pipeline};

/// `state,ep0,ep1,bound,enabled,suspended,silent`: the inherited file descriptors, the
/// FunctionFS state the previous process tracked and whether it went on after [`SILENCE`].
pub const ENV: &str = "USBKVM_RESUME";

/// Version of the handover ([`ENV`], the memfd layout, `Device::save_state`): a build takes
/// over only from one of the same version, which `usbkvm --self-test` prints for the deploy.
pub const FORMAT: u32 = 5;

/// `taken over <pid>` once a restarted process has restored everything, or `skipped: <why>`.
pub const STATUS: &str = "/run/usbkvm.restart";

/// No transfer for this long while reads are queued: the host has nothing to draw.
const SILENCE: Duration = Duration::from_secs(1);

/// How long a requested restart waits for the host to pause, for the queued reads and for a
/// keyboard or mouse batch to end (an agent batch may wait for the screen up to 10 s).
const WAIT: Duration = Duration::from_secs(25);

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Held while ep0 events are handled: the exec waits for the batch in progress.
pub static EP0: Mutex<()> = Mutex::new(());

/// Held by the signal thread while it takes a signal, and by a restart from its last check
/// through the exec: a signal is either taken by this process before that check (a SIGTERM
/// then stops the restart) or left pending for the next one.
pub static HANDOVER: Mutex<()> = Mutex::new(());

/// SIGTERM or SIGINT was taken (set under [`HANDOVER`]).
static STOPPING: AtomicBool = AtomicBool::new(false);

static RESUME: Mutex<Option<Resume>> = Mutex::new(None);

/// Held through a recovery re-plug; a restart in place waits for it.
static REPLUG: Mutex<()> = Mutex::new(());

/// A recovery re-plug was decided and has not ended (set before its thread starts, so a
/// restart in place that takes [`REPLUG`] first still knows to wait).
static REPLUG_PENDING: AtomicBool = AtomicBool::new(false);

/// Touched at each re-plug: by `cargo xtask deploy` when it restarts the service, and here.
const LAST_REPLUG: &str = "/run/usbkvm-deployed";

/// Held (`flock`) while a re-plug is decided and made, here and by `cargo xtask deploy`.
const REPLUG_LOCK: &str = "/run/usbkvm-replug.lock";

/// Takes [`REPLUG_LOCK`] until the file returned is dropped.
fn replug_lock() -> io::Result<File> {
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(REPLUG_LOCK)?;
    // SAFETY: flock on an open descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// Re-plugs in quick succession hung Windows' DisplayLink driver.
const REPLUG_INTERVAL: Duration = Duration::from_secs(300);

/// How long ago the device was last plugged: the last re-plug, or the Pi's boot.
fn last_replug() -> Option<Duration> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse::<f64>().ok()?;
    let boot = Duration::from_secs_f64(uptime);
    // A marker in the future (the clock stepped back: the Pi has no RTC) counts as just now.
    let marker = std::fs::metadata(LAST_REPLUG).and_then(|m| m.modified()).ok().map(|t| t.elapsed().unwrap_or(Duration::ZERO));
    Some(marker.map_or(boot, |m| m.min(boot)))
}

/// This process took over from a restart in place.
static RESUMED: AtomicBool = AtomicBool::new(false);

/// Whether this process took over from a restart in place (`main` read [`ENV`]).
pub fn resumed() -> bool {
    RESUMED.load(Ordering::SeqCst)
}

/// Writes [`STATUS`] (only where it can: not in tests off the Pi).
pub fn report(status: &str) {
    let _ = std::fs::write(STATUS, format!("{status}\n"));
}

/// Written by `usbkvm --reload` (with this process's id) right before it sends SIGUSR2,
/// after its checks: a SIGUSR2 without it (a unit that still sends it directly) is ignored.
pub const REQUEST: &str = "/run/usbkvm.reload";

/// SIGUSR2: asks the receive loop to restart in place at the next pause, when `usbkvm
/// --reload` asked for it.
pub fn request() {
    let pid = std::process::id().to_string();
    if std::fs::read_to_string(REQUEST).is_ok_and(|r| r.trim() == pid) {
        let _ = std::fs::remove_file(REQUEST);
        println!("Restart in place requested");
        REQUESTED.store(true, Ordering::SeqCst);
    } else {
        println!("SIGUSR2 ignored: a restart in place goes through `systemctl reload usbkvm` (usbkvm --reload)");
    }
}

/// The daemon is stopping: no restart from now on. Call it holding [`HANDOVER`].
pub fn stopping() {
    STOPPING.store(true, Ordering::SeqCst);
}

/// What the previous process handed over.
pub struct Resume {
    pub state: File,
    pub ep0: File,
    pub ep1: File,
    pub ffs: FfsState,
    /// The previous process went on after [`SILENCE`] with reads queued: the first transfer
    /// is checked.
    pub silent: bool,
}

/// Takes over what [`ENV`] names. Call it first thing in `main`, while the process has one
/// thread (it removes the variable). A value that does not name open files is ignored.
pub fn take_from_env() {
    let Some(value) = std::env::var_os(ENV) else { return };
    // SAFETY: no other thread exists yet (see above), so nothing reads the environment.
    unsafe { std::env::remove_var(ENV) };
    match parse(&value.to_string_lossy()) {
        Ok(resume) => {
            *lock(&RESUME) = Some(resume);
            RESUMED.store(true, Ordering::SeqCst);
        }
        Err(e) => logger::error(&format!("Ignoring {ENV}: {e}")),
    }
}

/// The handover of [`take_from_env`], once.
pub fn take() -> Option<Resume> {
    lock(&RESUME).take()
}

fn parse(value: &str) -> io::Result<Resume> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, format!("{value:?}"));
    let parts: Vec<i32> = value.split(',').map(|p| p.parse().map_err(|_| invalid())).collect::<io::Result<_>>()?;
    let [state, ep0, ep1, bound, enabled, suspended, silent] = parts[..] else { return Err(invalid()) };
    let mut files = Vec::new();
    for fd in [state, ep0, ep1] {
        // Only open descriptors, each once; from then on closed on exec again (nmcli and
        // the other children must not hold the endpoints).
        if fd < 3 || files.iter().any(|f: &File| f.as_raw_fd() == fd) {
            return Err(invalid());
        }
        set_inherited(fd, false)?;
        // SAFETY: the descriptor is open (fcntl above succeeded), was handed to this
        // process for this use, and nothing else in it owns it.
        files.push(unsafe { File::from_raw_fd(fd) });
    }
    let [mut state, ep0, ep1] = <[File; 3]>::try_from(files).map_err(|_| invalid())?;
    state.rewind()?;
    // SAFETY: fcntl on an open descriptor this process owns.
    if unsafe { libc::fcntl(ep1.as_raw_fd(), libc::F_SETFL, libc::fcntl(ep1.as_raw_fd(), libc::F_GETFL) | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Resume { state, ep0, ep1, ffs: FfsState { bound: bound != 0, enabled: enabled != 0, suspended: suspended != 0 }, silent: silent != 0 })
}

impl Resume {
    /// Reads the input state into `app` and the device state into `pipeline` (before its
    /// decoder is created, and before the server takes requests). Returns the part of a
    /// command the previous decoder carried, for the new one before any transfer.
    pub fn restore(&mut self, pipeline: &Pipeline, app: &App) -> io::Result<Vec<u8>> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("handover: {what}"));
        let mut input = io::BufReader::with_capacity(1 << 20, &mut self.state);
        let mut format = [0u8; 4];
        input.read_exact(&mut format)?;
        if u32::from_le_bytes(format) != FORMAT {
            return Err(invalid("another format"));
        }
        let mut held = [0u8; HELD_LEN];
        input.read_exact(&mut held)?;
        let mut kept = [0u8; KEPT_LEN];
        input.read_exact(&mut kept)?;
        let mut carry_len = [0u8; 4];
        input.read_exact(&mut carry_len)?;
        let carry_len = u32::from_le_bytes(carry_len) as usize;
        if carry_len > displaylink::MAX_CARRY {
            return Err(invalid("carried command too long"));
        }
        let mut carry = vec![0u8; carry_len];
        input.read_exact(&mut carry)?;
        pipeline.shared.lock().restore_state(&mut input)?;
        let mut rest = [0u8; 1];
        if input.read(&mut rest)? != 0 {
            return Err(invalid("trailing bytes"));
        }
        if !app.hid.thaw(&held) {
            return Err(invalid("a HID batch ran before the reports were restored"));
        }
        app.thaw(kept);
        Ok(carry)
    }
}

/// Writes what [`Resume::restore`] reads.
fn write_handover(state: &File, held: &[u8; HELD_LEN], kept: [u8; KEPT_LEN], carry: &[u8], device: &displaylink::Device) -> io::Result<()> {
    let mut out = BufWriter::with_capacity(1 << 20, state);
    out.write_all(&FORMAT.to_le_bytes())?;
    out.write_all(held)?;
    out.write_all(&kept)?;
    out.write_all(&(carry.len() as u32).to_le_bytes())?;
    out.write_all(carry)?;
    device.save_state(&mut out)?;
    out.flush()
}

/// The receive loop's side.
pub struct Restarter {
    ep0: RawFd,
    since: Option<Instant>,
    /// What the last attempt waited for, for the message when the wait runs out.
    waiting_for: &'static str,
    /// The last transfer of the host's session handed to the decoder ended on a frame sync
    /// (true before the first).
    ended_with_sync: bool,
    /// The receive loop's: no restart once the daemon is stopping.
    stop: StopToken,
    /// After a restart in place that went on with empty reads queued, until the first
    /// transfer is decoded.
    check_first_transfer: bool,
    /// This attempt went on after [`SILENCE`] with reads still queued.
    silent: bool,
}

impl Restarter {
    /// `check_first_transfer`: the previous process went on after [`SILENCE`] with reads
    /// queued ([`Resume::silent`]).
    pub fn new(ep0: RawFd, stop: StopToken, check_first_transfer: bool) -> Self {
        Self { ep0, since: None, waiting_for: "", ended_with_sync: true, stop, check_first_transfer, silent: false }
    }

    /// After the receive loop handed a transfer to the decoder: the first one after a restart
    /// in place must decode cleanly, or it is the rest of a transfer the exec cut (see the
    /// module docs), and the USB device is re-plugged so the host redraws the whole screen.
    fn transferred(&mut self, data: &[u8], decoder: &Decoder, pipeline: &Pipeline, usb: &UsbState) {
        // An empty completion gives the decoder nothing to check.
        if data.is_empty() || !std::mem::take(&mut self.check_first_transfer) {
            return;
        }
        decoder.flush();
        if pipeline.shared.lock().decode_errors() == 0 {
            return;
        }
        logger::error("Restarted in place, but the first transfer did not decode (the exec cut one)");
        let (udc, detached) = (usb.udc.clone(), usb.detached.clone());
        REPLUG_PENDING.store(true, Ordering::SeqCst);
        let replug = std::thread::Builder::new().name("Re-plug".into()).spawn(move || {
            // A restart in place waits for the whole re-plug: the next process would not
            // connect the device again. The file lock is the one `cargo xtask deploy` takes
            // to restart the service: one re-plug at a time, each after checking the last.
            let _replugging = lock(&REPLUG);
            let result = replug_lock().and_then(|_held| {
                if let Some(ago) = last_replug().filter(|ago| *ago < REPLUG_INTERVAL) {
                    logger::error(&format!(
                        "The device was re-plugged {} s ago, so it is not re-plugged again: the screen may show old parts until the host draws there",
                        ago.as_secs()
                    ));
                    return Ok(());
                }
                if detached.exists() {
                    logger::error("USB was disconnected meanwhile: the host redraws the screen when it is connected again");
                    return Ok(());
                }
                logger::error("Re-plugging the USB device so the host redraws the screen");
                std::fs::write(LAST_REPLUG, "")?;
                usbg::udc::soft_connect(&udc, false)?;
                std::thread::sleep(Duration::from_secs(1));
                // Disconnected now: the device must come back, whatever fails.
                let mut connected = usbg::udc::soft_connect(&udc, true);
                for _ in 0..5 {
                    let Err(e) = &connected else { break };
                    logger::error_with("Reconnecting the USB device failed; trying again", e);
                    std::thread::sleep(Duration::from_secs(1));
                    connected = usbg::udc::soft_connect(&udc, true);
                }
                connected
            });
            if let Err(e) = result {
                logger::error_with("Re-plug failed", &e);
            }
            REPLUG_PENDING.store(false, Ordering::SeqCst);
        });
        if let Err(e) = replug {
            REPLUG_PENDING.store(false, Ordering::SeqCst);
            logger::error_with("Re-plug failed", &e);
        }
    }

    /// Every transfer read from the endpoint goes through here: recorded, handed to the
    /// decoder, and (the first after a silent handover) checked.
    pub fn take(&mut self, data: &[u8], decoder: &mut Decoder, pipeline: &Pipeline, hooks: &Hooks, usb: &UsbState) {
        hooks.record(data);
        self.transfer(data);
        decoder.submit(data, &pipeline.counters);
        self.transferred(data, decoder, pipeline, usb);
    }

    /// The host went away: it will complete neither the command nor the frame it left
    /// unfinished, and the next bytes are the first of a new session.
    pub fn host_gone(&mut self, decoder: &mut Decoder) {
        decoder.discard_carry();
        self.ended_with_sync = true;
    }

    /// Records a transfer the receive loop hands to the decoder.
    fn transfer(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.ended_with_sync = displaylink::ends_with_frame_sync(data);
        }
    }

    /// When a restart is requested and the stream is at a pause, restarts in place (and
    /// does not return). Otherwise returns at once, or after giving up. Also called while
    /// the host has the function disabled: then nothing arrives and it goes at once.
    pub fn poll(&mut self, reader: &mut BulkReader, decoder: &mut Decoder, pipeline: &Pipeline, hooks: &Hooks, usb: &UsbState) {
        if !REQUESTED.load(Ordering::SeqCst) {
            return;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        let result = self.attempt(reader, decoder, pipeline, hooks, usb, since);
        // Not restarted: the receive loop queues its reads again (not here: on a disabled
        // function that would wait until the host enables it).
        reader.set_queued_target(DL_QUEUED_READS);
        let failed = match result {
            Ok(()) if since.elapsed() < WAIT => return,
            Ok(()) => format!("waited {} s for {}", WAIT.as_secs(), self.waiting_for),
            Err(e) => e.to_string(),
        };
        logger::error(&format!("Restart in place skipped: {failed}"));
        report(&format!("skipped: {failed}"));
        REQUESTED.store(false, Ordering::SeqCst);
        self.since = None;
    }

    /// `Ok`: not now (the host is drawing, or a HID batch runs). `Err`: the restart failed
    /// or cannot happen.
    fn attempt(
        &mut self,
        reader: &mut BulkReader,
        decoder: &mut Decoder,
        pipeline: &Pipeline,
        hooks: &Hooks,
        usb: &UsbState,
        since: Instant,
    ) -> io::Result<()> {
        let refuse = |why: &str| Err(io::Error::other(why.to_owned()));
        if self.stop.is_stopped() || STOPPING.load(Ordering::SeqCst) {
            return refuse("the daemon is stopping");
        }
        if hooks.recording() {
            return refuse("a DisplayLink capture (USBKVM_DL_RECORD) is being written");
        }
        if usb.ffs_state().is_running() && !self.ended_with_sync {
            self.waiting_for = "the host to pause its drawing (a transfer that ends on a frame sync)";
            return Ok(());
        }
        let time_left = WAIT.saturating_sub(since.elapsed());
        if !self.drain(reader, decoder, pipeline, hooks, usb, since) {
            // With less than a silence left, the earlier cause stands.
            if time_left >= SILENCE {
                self.waiting_for = "the host to end a frame (a transfer ending on a frame sync, with no command carried) and then pause";
            }
            return Ok(());
        }
        decoder.flush();
        let carry = decoder.carry();
        let Some((frozen, held)) = hooks.app().hid.freeze() else {
            self.waiting_for = "a keyboard or mouse batch to end";
            return Ok(());
        };
        // Between the steps of an agent's batch, or before the release after one whose client
        // left: the next process would not know that the agent has to release it.
        if frozen.holds_input() && hooks.app().agent_lock.try_lock().is_err() {
            self.waiting_for = "an agent to release the keys and buttons it holds";
            return Ok(());
        }
        let _replugging = lock(&REPLUG);
        if REPLUG_PENDING.load(Ordering::SeqCst) {
            self.waiting_for = "a re-plug of the USB device to end";
            return Ok(());
        }
        let _ep0 = lock(&EP0);
        let _signals = lock(&HANDOVER);
        if self.stop.is_stopped() || STOPPING.load(Ordering::SeqCst) {
            return refuse("the daemon is stopping");
        }
        // Under the lock, no event can change it any more before the exec.
        let ffs = usb.ffs_state();
        let (_agents, kept) = hooks.app().freeze();
        let state = memfd()?;
        write_handover(&state, &held, kept, &carry, &pipeline.shared.lock())?;
        let _spawning = crate::SPAWN_LOCK.write().unwrap_or_else(|e| e.into_inner());
        // A first transfer still to be checked passes the check on to the next process.
        let exec = Exec::prepare(&state, self.ep0, reader.as_raw_fd(), ffs, self.silent || self.check_first_transfer)?;
        // Reads still queued after a silence: the last look, right before the exec. Anything
        // the host sent meanwhile is taken now; then the state saved is old, and this
        // attempt is over (dropping `exec` closes the files on exec again).
        while reader.queued() > 0 {
            match reader.next(Some(Duration::ZERO)) {
                Ok(Some(transfer)) => {
                    let data = transfer.data().to_vec();
                    self.take(&data, decoder, pipeline, hooks, usb);
                    println!("Restart in place put off: the host drew during the handover");
                    self.waiting_for = "the host to stop drawing during the handover";
                    return Ok(());
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        Err(exec.run())
    }

    /// Lets the queued reads complete without queueing new ones, applying what they bring.
    /// True once no read is queued (or unread), or after [`SILENCE`] with the last transfer
    /// on a frame sync and no part of a command carried (the reads left are empty); false
    /// when [`WAIT`] ran out first.
    fn drain(&mut self, reader: &mut BulkReader, decoder: &mut Decoder, pipeline: &Pipeline, hooks: &Hooks, usb: &UsbState, since: Instant) -> bool {
        reader.set_queued_target(0);
        self.silent = false;
        let mut last_transfer = Instant::now();
        while reader.queued() > 0 {
            if since.elapsed() >= WAIT {
                return false;
            }
            match reader.next(Some(Duration::from_millis(100))) {
                Ok(Some(transfer)) => {
                    let data = transfer.data().to_vec();
                    self.take(&data, decoder, pipeline, hooks, usb);
                    last_transfer = Instant::now();
                }
                // Not queued again at this target.
                Err(e) if host_gone(&e) => self.host_gone(decoder),
                _ => {}
            }
            if last_transfer.elapsed() >= SILENCE && self.ended_with_sync {
                decoder.flush();
                if decoder.carry().is_empty() {
                    self.silent = true;
                    return true;
                }
            }
        }
        true
    }
}

/// This program ready to run again in this process, with the files inherited until it is
/// dropped (then they are closed on exec again).
struct Exec {
    fds: [RawFd; 3],
    path: CString,
    /// Owned here: `argv` and `envp` point into them.
    _args: Vec<CString>,
    _env: Vec<CString>,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}

impl Exec {
    fn prepare(state: &File, ep0: RawFd, ep1: RawFd, ffs: FfsState, silent: bool) -> io::Result<Exec> {
        let fds = [state.as_raw_fd(), ep0, ep1];
        // After a deploy the running binary is a deleted file: run the installed one.
        let exe = std::env::current_exe()?;
        let exe = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")).map_or(exe.clone(), Into::into);
        let value = format!("{},{},{},{},{},{},{}", fds[0], fds[1], fds[2], ffs.bound as u8, ffs.enabled as u8, ffs.suspended as u8, silent as u8);
        let path = CString::new(exe.clone().into_os_string().into_vec())?;
        let args = std::env::args_os().map(|a| CString::new(a.into_vec())).collect::<Result<Vec<_>, _>>()?;
        let mut env = std::env::vars_os()
            .filter(|(k, _)| k != ENV)
            .map(|(k, v)| {
                let mut entry = k.into_vec();
                entry.push(b'=');
                entry.extend(v.into_vec());
                CString::new(entry)
            })
            .collect::<Result<Vec<_>, _>>()?;
        env.push(CString::new(format!("{ENV}={value}"))?);
        // The heap buffers of the strings do not move with the vectors.
        let argv = args.iter().map(|a| a.as_ptr()).chain(std::iter::once(std::ptr::null())).collect();
        let envp = env.iter().map(|e| e.as_ptr()).chain(std::iter::once(std::ptr::null())).collect();
        let exec = Exec { fds, path, _args: args, _env: env, argv, envp };
        for fd in fds {
            set_inherited(fd, true)?;
        }
        println!("Restarting in place: {}", exe.display());
        Ok(exec)
    }

    /// Returns only on failure. Nothing but the system call: it follows the last look at the
    /// queued reads.
    fn run(&self) -> io::Error {
        // execve, not std's Command: that one clears the signal mask, and the signals must
        // stay blocked until the next process takes them.
        // SAFETY: NUL-terminated strings and NULL-terminated arrays owned by `self`.
        unsafe { libc::execve(self.path.as_ptr(), self.argv.as_ptr(), self.envp.as_ptr()) };
        io::Error::last_os_error()
    }
}

impl Drop for Exec {
    fn drop(&mut self) {
        for fd in self.fds {
            let _ = set_inherited(fd, false);
        }
    }
}

/// An anonymous file, closed on exec until [`Exec::prepare`] says otherwise.
fn memfd() -> io::Result<File> {
    // SAFETY: a valid C string.
    let fd = unsafe { libc::memfd_create(c"usbkvm-state".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor this function owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Clears (`inherit`) or sets close-on-exec.
fn set_inherited(fd: RawFd, inherit: bool) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor number; an invalid one fails with EBADF.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = if inherit { flags & !libc::FD_CLOEXEC } else { flags | libc::FD_CLOEXEC };
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use std::os::fd::IntoRawFd;
    use std::sync::Arc;

    use super::*;
    use crate::fake::{FakeHid, FakeScreen, FakeStats, FakeUsb, FakeVideo};

    /// A daemon as `start` finds it: nothing received, no key held.
    fn daemon() -> (Arc<Pipeline>, Hooks) {
        let options = crate::parse_options(&["-l", "127.0.0.1:0", "--decode-workers", "0"]).unwrap();
        let screen = Arc::new(FakeScreen::new(64, 48));
        let stats = Arc::new(FakeStats::default());
        let parts = crate::app::Parts {
            video: Arc::new(FakeVideo::new(screen.clone(), stats.clone())),
            hid: Arc::new(FakeHid::with_screen(screen.clone())),
            usb: Arc::new(FakeUsb::configured()),
            screen,
            stats,
        };
        (Pipeline::new(&options), Hooks::new(App::new(crate::app::Config::default(), parts), None))
    }

    fn closed_on_exec(fd: RawFd) -> bool {
        // SAFETY: fcntl on a descriptor number.
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    }

    /// Hands `state` over as an exec does, with two other files as ep0 and ep1.
    fn hand_over(state: File) -> Resume {
        let (ep0, ep1) = (File::open("/dev/null").unwrap(), File::open("/dev/zero").unwrap());
        let ffs = FfsState { bound: true, enabled: true, suspended: false };
        let exec = Exec::prepare(&state, ep0.as_raw_fd(), ep1.as_raw_fd(), ffs, true).unwrap();
        let env = exec._env.last().unwrap().to_str().unwrap().to_owned();
        // The next process owns the files now, and this one never gets to close them.
        std::mem::forget(exec);
        let fds = [state.into_raw_fd(), ep0.into_raw_fd(), ep1.into_raw_fd()];
        assert!(!fds.iter().any(|fd| closed_on_exec(*fd)));
        let resume = parse(env.strip_prefix("USBKVM_RESUME=").unwrap()).unwrap();
        assert!(fds.iter().all(|fd| closed_on_exec(*fd)));
        assert_eq!((resume.ffs, resume.silent), (ffs, true));
        resume
    }

    #[tokio::test]
    async fn the_next_process_takes_over_the_state() {
        let (pipeline, hooks) = daemon();
        // Two pixels written to the screen memory.
        pipeline.shared.lock().process(&[0xaf, 0x68, 0, 0, 0, 2, 0x12, 0x34, 0x56, 0x78]);
        assert!(hooks.app().hid.send_keyboard(&[crate::hid::KeyScan::new(0xE1, true)], false).await);
        hooks.keyboard_leds(2);
        hooks.app().update_agents_state(|s| s.paused = true);
        let (_frozen, held) = hooks.app().hid.freeze().unwrap();
        let (_agents, kept) = hooks.app().freeze();
        let state = memfd().unwrap();
        write_handover(&state, &held, kept, &[0xaf, 0x68], &pipeline.shared.lock()).unwrap();

        let (next, next_hooks) = daemon();
        assert_ne!(next.framebuffer_hash(), pipeline.framebuffer_hash());
        assert_eq!(hand_over(state).restore(&next, next_hooks.app()).unwrap(), [0xaf, 0x68]);
        assert_eq!(next.framebuffer_hash(), pipeline.framebuffer_hash());
        assert_eq!(next_hooks.app().hid.try_held().unwrap().keys, [0xE1]);
        // The host does not send its LEDs again: it saw no re-plug.
        assert_eq!(next_hooks.app().leds(), 2);
        assert!(next_hooks.app().agents_state().paused);
    }

    /// The receive loop's parts. The reads come from a pipe: empty, they fail with EAGAIN, as
    /// on an endpoint the host disabled.
    struct Receiver {
        pipeline: Arc<Pipeline>,
        hooks: Hooks,
        decoder: Decoder,
        reader: BulkReader,
        host: std::io::PipeWriter,
        usb: UsbState,
        restarter: Restarter,
    }

    impl Receiver {
        fn new() -> Self {
            let (pipeline, hooks) = daemon();
            let (bulk, host) = std::io::pipe().unwrap();
            // SAFETY: fcntl on a descriptor this function owns.
            assert_eq!(unsafe { libc::fcntl(bulk.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) }, 0);
            let reader = BulkReader::new(File::from(std::os::fd::OwnedFd::from(bulk)), 2, 4096).unwrap();
            let usb = UsbState::new(usbg::configfs::Gadget::new("/nonexistent"), String::new(), "/nonexistent/detached".into());
            // No ep0, so the exec cannot be prepared: an attempt that gets that far fails.
            let restarter = Restarter::new(-1, StopToken::new(), false);
            let receiver = Receiver { decoder: pipeline.decoder(), pipeline, hooks, reader, host, usb, restarter };
            receiver.enable(true);
            receiver
        }

        fn enable(&self, enabled: bool) {
            self.usb.set_ffs_state(FfsState { bound: true, enabled, suspended: false });
        }

        /// Two pixels, without the frame sync that ends a frame.
        fn draw_part_of_a_frame(&mut self) {
            self.host.write_all(&[0xaf, 0x68, 0, 0, 0, 2, 0x12, 0x34, 0x56, 0x78]).unwrap();
            let data = self.reader.next(Some(Duration::from_secs(10))).unwrap().expect("a transfer").data().to_vec();
            self.restarter.take(&data, &mut self.decoder, &self.pipeline, &self.hooks, &self.usb);
        }

        /// What a restart waits for, `None` when it goes as far as the exec.
        fn waits_for(&mut self) -> Option<&'static str> {
            self.restarter.waiting_for = "";
            let result = self.restarter.attempt(&mut self.reader, &mut self.decoder, &self.pipeline, &self.hooks, &self.usb, Instant::now());
            self.reader.set_queued_target(2);
            match result {
                Ok(()) => Some(self.restarter.waiting_for),
                Err(e) => {
                    assert_eq!(e.raw_os_error(), Some(libc::EBADF), "{e}");
                    None
                }
            }
        }
    }

    #[test]
    fn a_frame_the_host_left_unfinished_does_not_hold_up_a_restart() {
        let mut r = Receiver::new();
        r.draw_part_of_a_frame();
        assert!(r.waits_for().is_some_and(|w| w.contains("pause its drawing")));

        // The host leaves and is back, drawing nothing: the receive loop finds its reads failed.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !r.restarter.ended_with_sync && Instant::now() < deadline {
            let detached = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(20));
                    detached.store(true, Ordering::SeqCst);
                });
                super::super::receive_loop(&mut r.reader, &mut r.decoder, &mut r.restarter, &r.pipeline, &r.usb, &r.hooks, &detached);
            });
        }
        assert_eq!(r.waits_for(), None);

        // The same when a restart is asked for while the host is away.
        r.draw_part_of_a_frame();
        r.enable(false);
        r.reader.submit().unwrap();
        assert_eq!(r.waits_for(), None);
        r.enable(true);
        assert_eq!(r.waits_for(), None);
    }

    #[tokio::test]
    async fn an_agent_releases_what_it_holds_before_a_restart() {
        use crate::hid::KeyScan;
        let mut r = Receiver::new();
        let app = r.hooks.app().clone();
        let batch = app.agent_lock.lock().await;
        assert_eq!(r.waits_for(), None);
        assert!(app.hid.send_keyboard(&[KeyScan::new(0xE1, true)], false).await);
        assert!(r.waits_for().is_some_and(|w| w.contains("an agent")));
        assert!(app.hid.send_keyboard(&[KeyScan::new(0xE1, false)], false).await);
        assert_eq!(r.waits_for(), None);
        drop(batch);
        // A key held from the web UI goes along: its page releases it.
        assert!(app.hid.send_keyboard(&[KeyScan::new(0xE1, true)], false).await);
        assert_eq!(r.waits_for(), None);
    }

    #[test]
    fn another_layout_is_refused() {
        let (pipeline, hooks) = daemon();
        let (_frozen, held) = hooks.app().hid.freeze().unwrap();
        let file = || {
            let state = memfd().unwrap();
            write_handover(&state, &held, [0; KEPT_LEN], &[], &pipeline.shared.lock()).unwrap();
            state
        };
        let refused = |state: File| {
            let (next, next_hooks) = daemon();
            hand_over(state).restore(&next, next_hooks.app()).unwrap_err().to_string()
        };
        let mut other = file();
        other.rewind().unwrap();
        other.write_all(&(FORMAT + 1).to_le_bytes()).unwrap();
        assert_eq!(refused(other), "handover: another format");
        let mut longer = file();
        longer.write_all(&[0]).unwrap();
        assert_eq!(refused(longer), "handover: trailing bytes");
        let shorter = file();
        shorter.set_len(shorter.metadata().unwrap().len() - 1).unwrap();
        refused(shorter);
    }

    #[test]
    fn only_a_value_naming_open_files_is_taken() {
        // Closed by the last case, which takes it before it finds it named twice.
        let open = File::open("/dev/null").unwrap().into_raw_fd();
        for bad in ["", "1,2", "a,b,c,1,1,0,0", "0,1,2,1,1,0,0", "-1,-1,-1,1,1,0,0", "1000000,1000001,1000002,1,1,0,0"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse(&format!("{open},1,1,0,0")).is_err());
        assert!(parse(&format!("{open},{open},{open},1,1,0,0")).is_err());
    }
}
