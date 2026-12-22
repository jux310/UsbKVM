//! FunctionFS ep0 and endpoint files. Linux only.
//!
//! Order of use: [`Ep0::open`] on the mount, [`Ep0::write_descriptors`] (or
//! [`Ep0::write_descriptors_with_fallback`]), [`Ep0::write_strings`]; the
//! endpoint files `ep1`... exist from then on ([`open_ep`]). Then run
//! [`Ep0::process`] in a loop on its own thread. Closing ep0 of a bound
//! gadget makes the kernel unbind it.

use crate::desc::{ControlRequest, EVENT_SIZE, Event};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

/// Bound, enabled and suspended as tracked from ep0 events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FfsState {
    pub bound: bool,
    pub enabled: bool,
    pub suspended: bool,
}

impl FfsState {
    /// The receive loop runs only while enabled and bound.
    pub fn is_running(&self) -> bool {
        self.bound && self.enabled
    }

    fn apply(&mut self, ev: &Event) -> bool {
        match ev {
            // The kernel drops a pending UNBIND or DISABLE when it queues either of
            // these; the function is then neither enabled nor suspended.
            Event::Bind => *self = Self { bound: true, ..Self::default() },
            Event::Unbind => *self = Self::default(),
            Event::Enable => {
                self.enabled = true;
                self.bound = true;
            }
            Event::Disable => self.enabled = false,
            Event::Suspend => self.suspended = true,
            Event::Resume => self.suspended = false,
            Event::Setup(_) | Event::Unknown(_) => return false,
        }
        true
    }
}

impl AsRawFd for Ep0 {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }
}

/// Answers control requests delivered on ep0.
pub trait ControlHandler {
    /// One SETUP. Answer through `setup` (data in, data out, ack or stall).
    /// Returning `Ok` without answering acks it (zero-length data for IN,
    /// status stage for an OUT with `wLength` 0) or stalls it (an OUT with a
    /// data stage). An `Err` before any ep0 I/O stalls the request; an `Err`
    /// from the data stage (for example `EIDRM`, cancelled by the host)
    /// abandons it.
    fn setup(&mut self, setup: &mut Setup<'_>) -> io::Result<()>;

    /// Bind, unbind, enable, disable, suspend, resume (after `state` was updated).
    fn event(&mut self, _event: &Event, _state: FfsState) {}

    /// A SETUP that could not be completed; the loop carries on.
    fn setup_failed(&mut self, _request: &ControlRequest, _error: &io::Error) {}
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// One `read` returning the byte count.
fn read_once(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: buf is valid for writes of buf.len() bytes.
    let r = unsafe { libc::read(file.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r as usize) }
}

fn write_once(file: &File, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: buf is valid for reads of buf.len() bytes.
    let r = unsafe { libc::write(file.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r as usize) }
}

/// At least one `write` (an empty one sends a ZLP on ep0),
/// repeated until everything was written.
fn write_all(file: &File, buf: &[u8]) -> io::Result<()> {
    let mut done = 0;
    loop {
        let n = write_once(file, &buf[done..])?;
        if n == 0 && done < buf.len() {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        done += n;
        if done >= buf.len() {
            return Ok(());
        }
    }
}

/// The control endpoint of one FunctionFS instance.
pub struct Ep0 {
    file: File,
    state: FfsState,
}

impl Ep0 {
    /// Opens `<mount>/ep0` read-write.
    pub fn open(mount: &Path) -> io::Result<Self> {
        let path = mount.join("ep0");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        Ok(Self { file, state: FfsState::default() })
    }

    /// Takes over an ep0 file another process opened and set up (it stays open across
    /// `exec`), in the state that process tracked. The descriptors are already written.
    pub fn from_file(file: File, state: FfsState) -> Self {
        Self { file, state }
    }

    pub fn state(&self) -> FfsState {
        self.state
    }

    /// Writes a blob from [`crate::desc::descriptors_blob`].
    pub fn write_descriptors(&self, blob: &[u8]) -> io::Result<()> {
        write_all(&self.file, blob)
    }

    /// Writes `primary`; if the kernel rejects it with `EINVAL` (an unknown
    /// class or vendor descriptor such as DisplayLink's 0x5f on kernels
    /// without the patch), writes `fallback`. Returns whether `primary` was
    /// accepted.
    pub fn write_descriptors_with_fallback(&self, primary: &[u8], fallback: &[u8]) -> io::Result<bool> {
        match self.write_descriptors(primary) {
            Ok(()) => Ok(true),
            Err(e) if errno(&e) == libc::EINVAL => self.write_descriptors(fallback).map(|()| false),
            Err(e) => Err(e),
        }
    }

    /// Writes a blob from [`crate::desc::strings_blob`]; the endpoint files
    /// appear and the function becomes ready.
    pub fn write_strings(&self, blob: &[u8]) -> io::Result<()> {
        write_all(&self.file, blob)
    }

    /// Waits up to `timeout` (`None`: forever) for ep0 to be readable.
    pub fn wait_readable(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let mut p = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut p, 1, ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
        }
        Ok(r > 0)
    }

    /// One read of up to 64 events (blocking unless ep0 is non-blocking).
    /// `EIDRM` (a SETUP cancelled before it was read), `EINTR` and `EAGAIN`
    /// return the events read so far, i.e. none.
    pub fn read_events(&self, out: &mut Vec<Event>) -> io::Result<usize> {
        let mut buf = [0u8; EVENT_SIZE * 64];
        let n = match read_once(&self.file, &mut buf) {
            Ok(n) => n,
            Err(e) if matches!(errno(&e), libc::EIDRM | libc::EINTR | libc::EAGAIN) => 0,
            Err(e) => return Err(e),
        };
        let count = n / EVENT_SIZE;
        let (events, _) = buf[..count * EVENT_SIZE].as_chunks::<EVENT_SIZE>();
        out.extend(events.iter().map(Event::from_bytes));
        Ok(count)
    }

    /// `ProcessControlRequests`: waits up to `timeout` for events, reads one
    /// batch, updates [`FfsState`] and dispatches to `handler`. Returns the
    /// number of events handled (0 on timeout). A failed SETUP never ends the
    /// loop; only errors reading events are returned.
    pub fn process<H: ControlHandler + ?Sized>(&mut self, handler: &mut H, timeout: Option<Duration>) -> io::Result<usize> {
        if timeout.is_some() && !self.wait_readable(timeout)? {
            return Ok(0);
        }
        let mut events = Vec::new();
        let n = self.read_events(&mut events)?;
        for ev in &events {
            match ev {
                Event::Setup(req) => {
                    let mut s = Setup { file: &self.file, request: *req, answered: false, touched: false };
                    let r = handler.setup(&mut s);
                    let r = match r {
                        // USB 2.0 9.2.7: an unsupported request with an OUT
                        // data stage is stalled, not acked.
                        Ok(()) if !s.answered && !req.is_in() && req.length > 0 => s.stall(),
                        Ok(()) if !s.answered => s.ack(),
                        Err(e) if !s.touched => {
                            let _ = s.stall();
                            Err(e)
                        }
                        r => r,
                    };
                    if let Err(e) = r {
                        handler.setup_failed(req, &e);
                    }
                }
                _ => {
                    if self.state.apply(ev) {
                        handler.event(ev, self.state);
                        if *ev == Event::Unbind {
                            // Avoids a kernel deadlock when UDC is cleared.
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            }
        }
        Ok(n)
    }
}

/// The pending SETUP being answered.
pub struct Setup<'a> {
    file: &'a File,
    request: ControlRequest,
    answered: bool,
    touched: bool,
}

impl Setup<'_> {
    pub fn request(&self) -> &ControlRequest {
        &self.request
    }

    fn begin(&mut self) -> io::Result<()> {
        if self.answered {
            return Err(io::Error::other("control request already answered"));
        }
        self.answered = true;
        self.touched = true;
        Ok(())
    }

    /// IN data stage, truncated to `wLength` (the kernel ends a shorter one
    /// with a ZLP). `EIDRM` means the host cancelled the request.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if !self.request.is_in() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "write on an OUT control request"));
        }
        self.begin()?;
        write_all(self.file, &data[..data.len().min(self.request.length as usize)])
    }

    /// OUT data stage: one read of `buf.len()` bytes (at most `wLength`; an
    /// empty buffer completes the status stage of a request with `wLength`
    /// 0). The kernel completes the request with that read, so a short one
    /// is `UnexpectedEof` and is never retried (a second read would consume
    /// events as payload). `EIDRM` (host cancelled) is returned as an error.
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<()> {
        if self.request.is_in() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "read on an IN control request"));
        }
        if buf.len() > self.request.length as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "read longer than wLength"));
        }
        self.begin()?;
        if read_once(self.file, buf)? < buf.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(())
    }

    /// Reads the whole OUT data stage (`wLength` bytes).
    pub fn read_vec(&mut self) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; self.request.length as usize];
        self.read(&mut v)?;
        Ok(v)
    }

    /// Completes without data: a zero-length IN data stage, or the status
    /// stage of an OUT request with `wLength` 0.
    pub fn ack(&mut self) -> io::Result<()> {
        if self.request.is_in() { self.write(&[]) } else { self.read(&mut []) }
    }

    /// Halts ep0 for this request (I/O in the opposite direction; the
    /// kernel answers `EL2HLT`, which counts as success).
    pub fn stall(&mut self) -> io::Result<()> {
        self.begin()?;
        let r = if self.request.is_in() { read_once(self.file, &mut [0u8; 1]) } else { write_once(self.file, &[0u8; 1]) };
        match r {
            Err(e) if errno(&e) == libc::EL2HLT => Ok(()),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::other("ep0 did not stall")),
        }
    }
}

/// Direction of an endpoint file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Host to device: opened read-only.
    Out,
    /// Device to host: opened write-only.
    In,
}

/// Opens `<mount>/ep<n>`. With `nonblocking`, I/O on an endpoint the host has
/// not enabled fails with `EAGAIN` (AIO reads complete with it) instead of
/// waiting for the enable; the AIO receive loop wants that (see [`crate::aio`]).
pub fn open_ep(mount: &Path, n: u8, dir: Direction, nonblocking: bool) -> io::Result<File> {
    let path = mount.join(format!("ep{n}"));
    let mut o = OpenOptions::new();
    match dir {
        Direction::Out => o.read(true),
        Direction::In => o.write(true),
    };
    o.custom_flags(libc::O_CLOEXEC | if nonblocking { libc::O_NONBLOCK } else { 0 });
    o.open(&path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    fn event(kind: u8, req: ControlRequest) -> [u8; EVENT_SIZE] {
        let mut b = [0u8; EVENT_SIZE];
        b[..8].copy_from_slice(&req.to_bytes());
        b[8] = kind;
        b
    }

    /// Answers nothing, so `process` applies its defaults.
    #[derive(Default)]
    struct Ignore {
        setups: usize,
        events: Vec<(Event, FfsState)>,
        failed: Vec<ControlRequest>,
    }

    impl ControlHandler for Ignore {
        fn setup(&mut self, _: &mut Setup<'_>) -> io::Result<()> {
            self.setups += 1;
            Ok(())
        }
        fn event(&mut self, event: &Event, state: FfsState) {
            self.events.push((*event, state));
        }
        fn setup_failed(&mut self, request: &ControlRequest, _: &io::Error) {
            self.failed.push(*request);
        }
    }

    /// A socket stands in for ep0: the peer writes the events and sees what
    /// `process` does with each unanswered SETUP. The only byte sent back is
    /// the stall (a write) of the OUT request with a data stage; the IN ack is
    /// an empty write and the OUT ack with `wLength` 0 an empty read. A socket
    /// does not answer the stall with `EL2HLT`, so that request is also
    /// reported to `setup_failed`.
    #[test]
    fn process_dispatches_events_and_default_answers() {
        let (ours, mut peer) = UnixStream::pair().unwrap();
        let mut ep0 = Ep0 { file: File::from(std::os::fd::OwnedFd::from(ours)), state: FfsState::default() };
        let none = ControlRequest::default();
        let out_data = ControlRequest { request_type: 0x40, request: 0x12, length: 16, ..none };
        let out_no_data = ControlRequest { length: 0, ..out_data };
        let in_data = ControlRequest { request_type: 0xc0, length: 4, ..out_data };
        let batch: Vec<u8> = [event(0, none), event(4, out_data), event(4, out_no_data), event(4, in_data), event(2, none)].concat();
        peer.write_all(&batch).unwrap();

        let mut h = Ignore::default();
        let n = ep0.process(&mut h, Some(Duration::from_secs(5))).unwrap();
        assert_eq!(n, 5);
        assert_eq!(h.setups, 3);
        assert_eq!(h.failed, vec![out_data]);
        let bound = FfsState { bound: true, ..FfsState::default() };
        let running = FfsState { enabled: true, ..bound };
        assert_eq!(h.events, vec![(Event::Bind, bound), (Event::Enable, running)]);
        assert!(ep0.state().is_running());

        peer.set_nonblocking(true).unwrap();
        let mut back = [0xffu8; 8];
        assert_eq!(peer.read(&mut back).unwrap(), 1);
        assert_eq!(back[0], 0);

        // Timeout: nothing to read.
        let n = ep0.process(&mut h, Some(Duration::from_millis(10)));
        assert_eq!(n.unwrap(), 0);
    }

    /// The kernel drops an unread UNBIND when it queues the BIND after it.
    #[test]
    fn a_newly_bound_function_is_neither_enabled_nor_suspended() {
        let bound = FfsState { bound: true, ..FfsState::default() };
        for (again, expected) in [(Event::Bind, bound), (Event::Unbind, FfsState::default())] {
            let mut state = FfsState::default();
            for event in [Event::Bind, Event::Enable, Event::Suspend, again] {
                state.apply(&event);
            }
            assert_eq!(state, expected, "{again:?}");
        }
    }
}
