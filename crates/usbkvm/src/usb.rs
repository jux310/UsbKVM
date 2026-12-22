//! The USB gadget on the real crates: gadget setup, the DisplayLink receive and control
//! loops, USB state and keyboard LED monitoring, and the HID device nodes. Linux only.
//!
//! Gadget layout: ConfigFS gadget with the DisplayLink ids and strings, config `c.1` with
//! the FunctionFS function `dl` (mounted at `/dev/dl`), the boot keyboard `bkb` and the
//! composite absolute mouse `cms`; the boot mouse `bms` is created but only linked when a
//! client asks for it. The DisplayLink function has one bulk OUT endpoint read with 8
//! queued AIO reads of 2 MiB, and answers the vendor control requests from
//! `displaylink::Device` (EDID from `Edid::usbkvm`, the 0x5f vendor descriptor when the
//! kernel accepts it).
//!
//! USB safety:
//! - every bulk read stays queued: a failed read is resubmitted at once and a transfer
//!   that fails to decode is dropped without leaving the loop (`usbg::aio::BulkReader`);
//! - ep0 survives failed requests (`usbg::ffs::Ep0::process`);
//! - the receive loop never returns an error while running; if it dies anyway the process
//!   aborts (see `run_until`), which closes the FunctionFS files and detaches the device;
//! - on stop (SIGTERM, SIGINT) the control loop unbinds the UDC while it keeps reading
//!   ep0 events, before the process closes the endpoints;
//! - a restart in place (SIGUSR2) keeps the endpoints open and the gadget bound: see
//!   [`restart`].

use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use usbg::Event;
use usbg::aio::BulkReader;
use usbg::configfs::{self, DeviceIds, HidConfig};
use usbg::desc::{self, Descriptor, EndpointDescriptor, InterfaceDescriptor, flags};
use usbg::ffs::{self, ControlHandler, Direction, Ep0, FfsState, Setup};

use crate::app::Hooks;
use crate::backend::*;
use crate::cli::Options;
use crate::logger;
use crate::pipeline::{Decoder, Pipeline};

pub mod reload;
pub mod restart;

const LANG: u16 = 0x409;
const STRINGS: [&str; 3] = ["UsbKVM", "UsbKVM", "123456"];
const DL_FUNCTION: &str = "dl";
const KEYBOARD: &str = "bkb";
const BOOT_MOUSE: &str = "bms";
const ABSOLUTE_MOUSE: &str = "cms";
const CONFIG: &str = "c.1";

const ESHUTDOWN: i32 = libc::ESHUTDOWN;

/// Exists while the device is disconnected on purpose with the gadget still bound:
/// `usbkvm-recover.service` then leaves the "not attached" controller alone.
pub const DETACHED: &str = "/run/usbkvm.detached";

pub fn platform(options: &Options) -> Result<Platform> {
    let udc = options.udc_name()?;
    let gadget = configfs::Gadget::new(&options.gadget);
    let pipeline = Pipeline::new(options);
    let usb = Arc::new(UsbState {
        gadget: gadget.clone(),
        udc,
        enabled: AtomicBool::new(false),
        bound: AtomicBool::new(false),
        suspended: AtomicBool::new(false),
        driver: Mutex::default(),
        detached: DETACHED.into(),
    });
    let hid = Arc::new(UsbHid::new(usb.clone()));
    Ok(Platform {
        screen: pipeline.clone(),
        video: pipeline.clone(),
        hid: hid.clone(),
        usb: usb.clone(),
        stats: pipeline.clone(),
        gadget: Box::new(UsbGadget { gadget, pipeline, usb, hid, mount: None, resume: restart::take() }),
    })
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// ESHUTDOWN (host gone, function disabled) or EAGAIN (a read queued just as the host
/// disabled it, on the non-blocking ep1).
fn host_gone(e: &io::Error) -> bool {
    matches!(errno(e), ESHUTDOWN | libc::EAGAIN)
}

/// The host going away is expected and only logged with debug logging on.
fn ignored(e: &io::Error) -> bool {
    !logger::debug_enabled() && host_gone(e)
}

fn udc_state(udc: &str) -> io::Result<UdcState> {
    Ok(UdcState::parse(&usbg::udc::state(udc)?))
}

/// The UDC and the DisplayLink function state.
pub struct UsbState {
    gadget: configfs::Gadget,
    udc: String,
    enabled: AtomicBool,
    bound: AtomicBool,
    suspended: AtomicBool,
    /// Reset when the host unbinds the function.
    driver: Mutex<HostDriver>,
    /// [`DETACHED`].
    detached: PathBuf,
}

impl UsbState {
    fn forget_detached(&self) {
        let _ = std::fs::remove_file(&self.detached);
    }

    /// Binds the gadget to `udc`, which also connects it.
    fn bind_to(&self, udc: &str) -> io::Result<()> {
        self.forget_detached();
        self.gadget.bind(udc)
    }

    fn ffs_state(&self) -> FfsState {
        FfsState { bound: self.bound.load(Ordering::SeqCst), enabled: self.enabled.load(Ordering::SeqCst), suspended: self.suspended.load(Ordering::SeqCst) }
    }

    fn set_ffs_state(&self, state: FfsState) {
        if !state.bound {
            *self.driver.lock().unwrap_or_else(|e| e.into_inner()) = HostDriver::default();
        }
        self.bound.store(state.bound, Ordering::SeqCst);
        self.enabled.store(state.enabled, Ordering::SeqCst);
        self.suspended.store(state.suspended, Ordering::SeqCst);
    }
}

impl Usb for UsbState {
    fn udc_state(&self) -> io::Result<UdcState> {
        udc_state(&self.udc)
    }

    fn gadget_bound(&self) -> io::Result<bool> {
        Ok(!self.gadget.udc()?.is_empty())
    }

    fn bind(&self) -> io::Result<()> {
        self.bind_to(&self.udc)
    }

    fn soft_connect(&self, connect: bool) -> io::Result<()> {
        if connect {
            self.forget_detached();
            return usbg::udc::soft_connect(&self.udc, true);
        }
        // First, so the check never sees the disconnect without it.
        std::fs::write(&self.detached, "")?;
        usbg::udc::soft_connect(&self.udc, false).inspect_err(|_| self.forget_detached())
    }

    fn display_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    fn host_driver(&self) -> HostDriver {
        *self.driver.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl UsbState {
    /// Notes what a control request shows of the host's driver; logs each new trait once.
    fn note_driver(&self, request: &displaylink::ControlRequest, data: &[u8]) {
        let mut driver = self.driver.lock().unwrap_or_else(|e| e.into_inner());
        let before = *driver;
        if request.request == 0x02 && request.is_vendor() && request.is_direction_in() && driver.edid_index.is_none() {
            driver.edid_index = Some(request.index);
        }
        if request.request == 0x12
            && request.wants_out_data()
            && let Some(i) = displaylink::vendor::KNOWN_ENCRYPTION_KEYS.iter().position(|k| k[..] == data[..])
        {
            driver.key = Some(i as u8 + 1);
        }
        if *driver != before {
            println!(
                "DisplayLink host driver: EDID index {}, key {}{}",
                driver.edid_index.map_or("-".into(), |i| format!("{i:#06x}")),
                driver.key.map_or("-".into(), |k| k.to_string()),
                if driver.is_windows() { " (Windows)" } else { "" }
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Mouse {
    None,
    Boot,
    Absolute,
}

struct HidInner {
    /// Device node of each function (keyboard, boot mouse, absolute mouse), looked up again
    /// after an error.
    paths: [Option<PathBuf>; 3],
}

/// The HID functions (`/dev/hidgN`).
pub struct UsbHid {
    usb: Arc<UsbState>,
    /// The linked mouse function (`Mouse` as u8), readable without the lock that a mouse
    /// switch holds through the unbind and rebind.
    mouse: AtomicU8,
    inner: Arc<Mutex<HidInner>>,
}

fn slot(function: HidFunction) -> usize {
    match function {
        HidFunction::Keyboard => 0,
        HidFunction::BootMouse => 1,
        HidFunction::AbsoluteMouse => 2,
    }
}

fn function_name(function: HidFunction) -> &'static str {
    match function {
        HidFunction::Keyboard => KEYBOARD,
        HidFunction::BootMouse => BOOT_MOUSE,
        HidFunction::AbsoluteMouse => ABSOLUTE_MOUSE,
    }
}

/// The `/dev` node of a HID function, `None` while the gadget is not bound.
fn hid_dev_path(gadget: &configfs::Gadget, name: &str) -> io::Result<Option<PathBuf>> {
    match gadget.hid(name).dev()? {
        Some((major, minor)) => usbg::devutils::find_dev_path(major, minor),
        None => Ok(None),
    }
}

impl UsbHid {
    fn new(usb: Arc<UsbState>) -> Self {
        Self { usb, mouse: AtomicU8::new(Mouse::None as u8), inner: Arc::new(Mutex::new(HidInner { paths: [None, None, None] })) }
    }

    fn set_mouse(&self, mouse: Mouse) {
        self.mouse.store(mouse as u8, Ordering::SeqCst);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HidInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Links `name` instead of the other mouse function, unbinding the UDC while the links
    /// change (the host sees a re-plug). It binds again whenever the gadget was bound (not
    /// only when the device was configured), also when changing the links failed, so a
    /// sleeping host or an error does not leave the device detached.
    fn use_mouse_function(&self, name: &str) -> io::Result<()> {
        logger::debug(|| format!("Enabling USB function {name}"));
        let gadget = &self.usb.gadget;
        let config = gadget.config(CONFIG);
        let initial_udc = gadget.udc()?;
        if !initial_udc.is_empty() {
            logger::debug(|| "Setting UDC to empty".to_owned());
            gadget.unbind()?;
        }
        let relinked = (|| {
            for f in [BOOT_MOUSE, ABSOLUTE_MOUSE] {
                config.unlink(&gadget.hid(f))?;
            }
            config.link(&gadget.hid(name))
        })();
        if !initial_udc.is_empty() {
            logger::debug(|| format!("Setting UDC to {initial_udc}"));
            self.usb.bind_to(&initial_udc)?;
        }
        relinked
    }
}

impl HidDevice for UsbHid {
    fn open(&self, function: HidFunction, may_switch: bool) -> io::Result<Option<Box<dyn HidWriter>>> {
        let mut inner = self.lock();
        let wanted = match function {
            HidFunction::Keyboard => None,
            HidFunction::BootMouse => Some(Mouse::Boot),
            HidFunction::AbsoluteMouse => Some(Mouse::Absolute),
        };
        if let Some(mouse) = wanted
            && self.mouse.load(Ordering::SeqCst) != mouse as u8
        {
            if !may_switch {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "switching the mouse function re-plugs the USB device"));
            }
            // Forget the old mouse first: a failed switch leaves the links unknown.
            self.set_mouse(Mouse::None);
            inner.paths[1] = None;
            inner.paths[2] = None;
            self.use_mouse_function(function_name(function))?;
            self.set_mouse(mouse);
        }
        let i = slot(function);
        if inner.paths[i].is_none() {
            inner.paths[i] = hid_dev_path(&self.usb.gadget, function_name(function))?;
        }
        let Some(path) = inner.paths[i].clone() else {
            return Ok(None);
        };
        match usbg::hid::open_writer(&path) {
            Ok(file) => Ok(Some(Box::new(UsbHidWriter { file, inner: self.inner.clone(), slot: i }))),
            Err(e) => {
                inner.paths[i] = None;
                Err(e)
            }
        }
    }

    fn absolute_mouse_active(&self) -> bool {
        self.mouse.load(Ordering::SeqCst) == Mouse::Absolute as u8
    }
}

struct UsbHidWriter {
    file: std::fs::File,
    inner: Arc<Mutex<HidInner>>,
    slot: usize,
}

impl HidWriter for UsbHidWriter {
    fn write_report(&mut self, report: &[u8]) -> io::Result<()> {
        let result = usbg::hid::write_report(&mut self.file, report);
        if result.is_err() {
            // Look the node up again next time (the gadget may have been re-bound).
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).paths[self.slot] = None;
        }
        result
    }
}

/// The gadget lifecycle.
pub struct UsbGadget {
    gadget: configfs::Gadget,
    pipeline: Arc<Pipeline>,
    usb: Arc<UsbState>,
    hid: Arc<UsbHid>,
    mount: Option<PathBuf>,
    /// Handed over by the previous process (restart in place).
    resume: Option<restart::Resume>,
}

impl Gadget for UsbGadget {
    fn configure(&mut self) -> Result<()> {
        let gadget = &self.gadget;
        if self.resume.is_some() {
            // Bound, as the previous process left it: changing a link would re-plug.
            let boot_mouse = gadget.config(CONFIG).linked()?.iter().any(|name| name == gadget.hid(BOOT_MOUSE).dir_name());
            self.hid.lock().paths = [None, None, None];
            self.hid.set_mouse(if boot_mouse { Mouse::Boot } else { Mouse::Absolute });
            return Ok(());
        }
        gadget.ensure_created().with_context(|| format!("Cannot create {}", gadget.path().display()))?;
        gadget.set_ids(&DeviceIds::USBKVM)?;
        gadget.set_strings(LANG, STRINGS[0], STRINGS[1], STRINGS[2])?;

        let config = gadget.config(CONFIG);
        config.ensure_created()?;
        config.unlink_all()?;
        config.set_max_power(500)?;

        let dl = gadget.ffs(DL_FUNCTION);
        dl.ensure_created()?;
        self.mount = Some(usbg::devutils::mount_functionfs_dev(DL_FUNCTION).context("Cannot mount FunctionFS dl at /dev/dl")?);

        let keyboard = gadget.hid(KEYBOARD);
        keyboard.ensure_created()?;
        keyboard.configure(&HidConfig::boot_keyboard())?;
        let boot_mouse = gadget.hid(BOOT_MOUSE);
        boot_mouse.ensure_created()?;
        boot_mouse.configure(&HidConfig::boot_mouse())?;
        let composite = usbg::hid::composite_mouse_descriptor();
        let absolute_mouse = gadget.hid(ABSOLUTE_MOUSE);
        absolute_mouse.ensure_created()?;
        absolute_mouse.configure(&HidConfig::composite_mouse(&composite))?;

        config.link(&dl)?;
        config.link(&keyboard)?;
        config.link(&absolute_mouse)?;
        self.hid.lock().paths = [None, None, None];
        self.hid.set_mouse(Mouse::Absolute);
        Ok(())
    }

    fn start(&mut self, hooks: Hooks) -> Result<GadgetLoops> {
        let shared = self.pipeline.shared.clone();
        let resumed = self.resume.is_some();
        let check_first_transfer = self.resume.as_ref().is_some_and(|r| r.silent);
        let mut carry = Vec::new();
        let (ep0, ep1, supported) = match self.resume.take() {
            Some(mut resume) => {
                carry = resume.restore(&self.pipeline, hooks.app()).context("Cannot take over the DisplayLink state")?;
                self.usb.set_ffs_state(resume.ffs);
                let supported = shared.lock().vendor_descriptor_supported();
                logger::debug(|| format!("Restarted in place: {:?}, vendor descriptor supported: {supported}", resume.ffs));
                (Ep0::from_file(resume.ep0, resume.ffs), resume.ep1, supported)
            }
            None => self.open_function()?,
        };
        let ep0_fd = ep0.as_raw_fd();
        let mut ep0 = ep0;
        let mut reader = BulkReader::displaylink(ep1)?;
        let mut decoder = self.pipeline.decoder();
        // The command the previous decoder had begun, ended by the next transfer.
        if !carry.is_empty() {
            decoder.submit(&carry, &self.pipeline.counters);
        }
        // The restored screen, published as if the host had just synced.
        self.pipeline.publish_now();
        if resumed {
            println!("Restarted in place: screen and input state taken over");
            // `usbkvm --reload` waits for it.
            restart::report(&format!("taken over {}", std::process::id()));
        }
        let pipeline = self.pipeline.clone();
        let usb = self.usb.clone();
        let receive_usb = usb.clone();
        let receive_hooks = hooks.clone();
        if resumed {
            // No FunctionFS event reports the state the previous process left.
            match udc_state(&usb.udc) {
                Ok(s) => hooks.usb_state(s),
                Err(e) => logger::error_with("Error while monitoring USB state", &e),
            }
        }

        spawn_keyboard_leds(self.gadget.clone(), hooks.clone());

        let gadget = self.gadget.clone();
        let constants = {
            let device = shared.lock();
            Constants { edid: *device.edid(), vendor_descriptor: device.vendor_descriptor(), vendor_descriptor_supported: supported }
        };
        // The reads stay queued until the gadget is detached: the receive loop does not
        // stop with the stop token but when the control loop has unbound the UDC.
        let detached = Arc::new(AtomicBool::new(false));
        let receive_detached = detached.clone();
        Ok(GadgetLoops {
            receive: Box::new(move |stop: StopToken| {
                let restarter = restart::Restarter::new(ep0_fd, stop, check_first_transfer);
                receive_loop(&mut reader, &mut decoder, restarter, &pipeline, &receive_usb, &receive_hooks, &receive_detached);
                Ok(())
            }),
            control: Box::new(move |stop: StopToken| {
                let mut handler = DlControl { shared, constants, usb, hooks };
                let result = control_loop(&mut ep0, &mut handler, &stop);
                if stop.is_stopped() {
                    detach(&gadget, &mut ep0, &mut handler);
                    detached.store(true, Ordering::SeqCst);
                }
                result
            }),
        })
    }
}

impl UsbGadget {
    /// Writes the FunctionFS descriptors and strings and opens the bulk endpoint. Returns
    /// ep0, ep1 and whether the kernel took the vendor descriptor.
    fn open_function(&mut self) -> Result<(Ep0, std::fs::File, bool)> {
        let mount = self.mount.clone().context("the gadget is not configured")?;
        let shared = &self.pipeline.shared;
        let ep0 = Ep0::open(&mount)?;
        let interface: Descriptor = InterfaceDescriptor {
            interface_number: 0,
            alternate_setting: 0,
            num_endpoints: 1,
            interface_class: 0xff,
            interface_subclass: 0,
            interface_protocol: 0,
            interface_string_index: 1,
        }
        .into();
        let endpoint: Descriptor = EndpointDescriptor { endpoint_address: 1, attributes: 0x02, max_packet_size: 512, interval: 0 }.into();
        let vendor = Descriptor::from_bytes(&shared.lock().vendor_descriptor().bytes()).map_err(|_| anyhow::anyhow!("invalid vendor descriptor"))?;
        let extra = flags::ALL_CTRL_RECIP | flags::CONFIG0_SETUP;
        let with_vendor = [interface.clone(), vendor, endpoint.clone()];
        let without_vendor = [interface, endpoint];
        let primary = desc::descriptors_blob(&with_vendor, &with_vendor, &[], extra)?;
        let fallback = desc::descriptors_blob(&without_vendor, &without_vendor, &[], extra)?;
        let supported = ep0.write_descriptors_with_fallback(&primary, &fallback).context("Cannot write the FunctionFS descriptors")?;
        shared.lock().set_vendor_descriptor_supported(supported);
        ep0.write_strings(&desc::strings_blob(LANG, &STRINGS)?).context("Cannot write the FunctionFS strings")?;
        logger::debug(|| format!("USB descriptors and strings configured, vendor descriptor supported: {supported}"));

        // Non-blocking: a read queued on a disabled endpoint fails at once instead of
        // waiting for the host (see `receive_loop`).
        let ep1 = ffs::open_ep(&mount, 1, Direction::Out, true)?;
        Ok((ep0, ep1, supported))
    }
}

/// Rate-limited error log for read and decode errors.
struct ErrorLog {
    count: u64,
    last: Option<Instant>,
}

impl ErrorLog {
    fn report(&mut self, message: impl FnOnce(u64) -> String) {
        self.count += 1;
        let now = Instant::now();
        if self.last.is_none_or(|t| now.duration_since(t) > Duration::from_secs(5)) {
            self.last = Some(now);
            logger::error(&message(self.count));
        }
    }
}

/// The DisplayLink receive loop: while the host has the function enabled, takes
/// each completed read (the reader has already queued the next one), records it and hands
/// it to the decoder. Never returns early: a failed read or decode only logs.
fn receive_loop(
    reader: &mut BulkReader,
    decoder: &mut Decoder,
    mut restarter: restart::Restarter,
    pipeline: &Pipeline,
    usb: &UsbState,
    hooks: &Hooks,
    detached: &AtomicBool,
) {
    let mut read_errors = ErrorLog { count: 0, last: None };
    let counters = &pipeline.counters;
    // The reads are queued by `next`, only while the host has the function enabled, on a
    // non-blocking ep1: queueing on a disabled endpoint would otherwise wait in the kernel
    // until the host enables it, and the loop must stay free for a restart in place.
    while !detached.load(Ordering::SeqCst) {
        restarter.poll(reader, decoder, pipeline, hooks, usb);
        if !(usb.enabled.load(Ordering::SeqCst) && usb.bound.load(Ordering::SeqCst)) {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let start = Instant::now();
        let failed = match reader.next(Some(Duration::from_millis(100))) {
            Ok(Some(transfer)) => {
                counters.io_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                // The device model reports decode errors as events (logged by the pipeline)
                // and drops the rest of the transfer; nothing here can end the loop.
                restarter.take(transfer.data(), decoder, pipeline, hooks, usb);
                continue;
            }
            Ok(None) => None,
            Err(e) => Some(e),
        };
        counters.io_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let Some(e) = failed else { continue };
        if e.kind() == io::ErrorKind::Interrupted {
            // A signal (SIGUSR1, SIGTERM) interrupted the wait; the reads are still queued
            // (or are resubmitted when they complete with EINTR).
            continue;
        }
        if e.raw_os_error().is_some() && reader.queued() > 0 {
            // A failed read, already resubmitted (ESHUTDOWN when the host disables the
            // function, ENOMEM when the kernel lacks a 2 MiB buffer, EINTR).
            if !ignored(&e) {
                read_errors.report(|n| format!("USB read failed ({n} so far), resubmitting: {e}"));
            }
            if host_gone(&e) {
                // Nothing more comes of a command the host left unfinished: the next bytes
                // are the first of a new session.
                decoder.discard_carry();
            }
            if errno(&e) != ESHUTDOWN {
                // A read that keeps failing would otherwise spin a core.
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            if !ignored(&e) {
                logger::error_with("IO error receiving framebuffer", &e);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// What ep0 answers without the device lock (the decoder holds it for whole transfers
/// and frame syncs, so control requests must not wait for it).
#[derive(Clone, Copy)]
struct Constants {
    edid: [u8; 128],
    vendor_descriptor: displaylink::VendorDescriptor,
    vendor_descriptor_supported: bool,
}

impl Constants {
    /// The IN replies of `Device::control` that do not read the device RAM: EDID 0x02,
    /// checksum 0x05, flags 0x06 and GET_DESCRIPTOR 0x5f00. `None`: ask the device.
    fn reply(&self, req: &displaylink::ControlRequest) -> Option<Vec<u8>> {
        use displaylink::vendor;
        if !(req.is_device_recipient() && req.is_direction_in()) {
            return None;
        }
        if req.is_vendor() {
            match req.request {
                0x02 if matches!(req.index, 0xa1 | 0x10a1) => Some(vendor::edid_response(&self.edid, req.value.swap_bytes() as u32, req.length)),
                0x05 => Some(self.vendor_descriptor.checksum().to_le_bytes().to_vec()),
                0x06 => Some(vendor::device_flags(self.vendor_descriptor_supported).to_le_bytes().to_vec()),
                _ => None,
            }
        } else if req.is_get_descriptor() && req.value == 0x5f00 {
            Some(self.vendor_descriptor.bytes().to_vec())
        } else {
            None
        }
    }
}

struct DlControl {
    shared: Arc<displaylink::SharedDevice>,
    constants: Constants,
    usb: Arc<UsbState>,
    hooks: Hooks,
}

impl ControlHandler for DlControl {
    fn setup(&mut self, setup: &mut Setup<'_>) -> io::Result<()> {
        let r = *setup.request();
        logger::debug(|| format!("control setup(0x{:02x}, 0x{:02x}, 0x{:04x}, 0x{:04x}, {})", r.request_type, r.request, r.value, r.index, r.length));
        let request = displaylink::ControlRequest { request_type: r.request_type, request: r.request, value: r.value, index: r.index, length: r.length };
        let data = if request.wants_out_data() { setup.read_vec()? } else { Vec::new() };
        if request.wants_out_data() && request.request == 0x12 && !displaylink::vendor::KNOWN_ENCRYPTION_KEYS.iter().any(|k| k[..] == data[..]) {
            // The host picks the length (up to 64 KiB): the start is enough.
            logger::error(&format!("Unexpected encryption key ({} bytes): {}", data.len(), hex(&data[..data.len().min(32)])));
        }
        self.usb.note_driver(&request, &data);
        let reply = match self.constants.reply(&request) {
            Some(bytes) => displaylink::ControlReply::In(bytes),
            // RAM reads and writes share the device with the decoder.
            None => self.shared.lock().control(&request, &data),
        };
        match reply {
            displaylink::ControlReply::In(bytes) => setup.write(&bytes),
            displaylink::ControlReply::Out => Ok(()),
            displaylink::ControlReply::Unhandled => Ok(()),
        }
    }

    fn event(&mut self, event: &Event, state: FfsState) {
        self.usb.set_ffs_state(state);
        logger::debug(|| format!("FunctionFS state changed ({event:?}): bound={} enabled={} suspended={}", state.bound, state.enabled, state.suspended));
        match udc_state(&self.usb.udc) {
            Ok(s) => self.hooks.usb_state(s),
            Err(e) => logger::error_with("Error while monitoring USB state", &e),
        }
    }

    fn setup_failed(&mut self, request: &usbg::ControlRequest, error: &io::Error) {
        // The host cancelled or reset the request (EIDRM, ESHUTDOWN): abandon it.
        logger::debug(|| format!("Control request {request:?} abandoned: {error}"));
    }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// Answers control requests until the stop token is set. An error reading ep0 events ends
/// the daemon (systemd restarts it). Each batch of events is handled under
/// [`restart::EP0`], so a restart in place never cuts a control request in half.
fn control_loop(ep0: &mut Ep0, handler: &mut DlControl, stop: &StopToken) -> Result<()> {
    while !stop.is_stopped() {
        if ep0.wait_readable(Some(Duration::from_millis(100))).context("FunctionFS ep0 failed")? {
            let _batch = restart::EP0.lock().unwrap_or_else(|e| e.into_inner());
            ep0.process(handler, Some(Duration::ZERO)).context("FunctionFS ep0 failed")?;
        }
    }
    Ok(())
}

/// Orderly stop: unbinds the gadget from the UDC (the host sees an unplug instead of a
/// device whose endpoints nobody services) while ep0 events are still being read, then
/// lets the process close the endpoints. systemd's ExecStop does the same first; a second
/// unbind is harmless.
fn detach(gadget: &configfs::Gadget, ep0: &mut Ep0, handler: &mut DlControl) {
    match gadget.udc() {
        Ok(udc) if !udc.is_empty() => {}
        _ => return,
    }
    logger::debug(|| "Detaching from the UDC".to_owned());
    let unbind_gadget = gadget.clone();
    let done = Arc::new(AtomicBool::new(false));
    let unbind_done = done.clone();
    let thread = std::thread::Builder::new().name("UDC detach".into()).spawn(move || {
        if let Err(e) = unbind_gadget.unbind() {
            logger::error_with("Detach failed", &e);
        }
        unbind_done.store(true, Ordering::SeqCst);
    });
    if thread.is_err() {
        let _ = gadget.unbind();
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
        let processed = {
            let _batch = restart::EP0.lock().unwrap_or_else(|e| e.into_inner());
            ep0.process(handler, Some(Duration::from_millis(20)))
        };
        if processed.is_err() {
            break;
        }
    }
}

/// Keyboard LED monitor: blocking reads of the boot keyboard's output reports.
fn spawn_keyboard_leds(gadget: configfs::Gadget, hooks: Hooks) {
    let spawned = std::thread::Builder::new().name("Keyboard LEDs".into()).spawn(move || {
        let mut path: Option<PathBuf> = None;
        loop {
            let result: io::Result<()> = (|| {
                if path.as_deref().is_some_and(|p: &Path| !p.exists()) {
                    path = None;
                }
                if path.is_none() {
                    path = hid_dev_path(&gadget, KEYBOARD)?;
                }
                match &path {
                    None => std::thread::sleep(Duration::from_secs(1)),
                    Some(p) => {
                        if let Some(report) = usbg::hid::read_leds(p)? {
                            hooks.keyboard_leds(report.0);
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = result {
                path = None;
                if !ignored(&e) {
                    logger::debug(|| format!("Keyboard LEDs monitor: {e}"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    });
    if let Err(e) = spawned {
        logger::error_with("Cannot start the keyboard LED monitor", &e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use displaylink::{ControlRequest, Device, Edid};

    /// The recovery check leaves the Pi alone while the device is disconnected on purpose,
    /// and only then.
    #[test]
    fn a_disconnect_is_noted_until_the_device_is_attached_again() {
        let dir = std::env::temp_dir().join(format!("usbkvm-detached-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("udc")).unwrap();
        std::fs::write(dir.join("UDC"), "\n").unwrap();
        let usb = UsbState {
            gadget: configfs::Gadget::new(&dir),
            // Absolute, so it stands for the directory in /sys/class/udc.
            udc: dir.join("udc").to_str().unwrap().to_owned(),
            enabled: AtomicBool::new(false),
            bound: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            driver: Mutex::default(),
            detached: dir.join("detached"),
        };
        usb.soft_connect(false).unwrap();
        assert!(usb.detached.exists());
        usb.soft_connect(true).unwrap();
        assert!(!usb.detached.exists());
        usb.soft_connect(false).unwrap();
        usb.bind().unwrap();
        assert!(!usb.detached.exists());
        // No controller to disconnect.
        std::fs::remove_dir_all(dir.join("udc")).unwrap();
        assert!(usb.soft_connect(false).is_err());
        assert!(!usb.detached.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The lock-free replies equal `Device::control` for every request they answer.
    #[test]
    fn constant_replies_match_the_device() {
        for supported in [false, true] {
            let mut device = Device::new(&Edid::usbkvm(), 1920, 1080, 1920 * 1080);
            device.set_vendor_descriptor_supported(supported);
            let constants = Constants { edid: *device.edid(), vendor_descriptor: device.vendor_descriptor(), vendor_descriptor_supported: supported };
            let mut answered = 0;
            for request_type in [0x80u8, 0xc0, 0xc1, 0x40, 0x00] {
                for request in [0x02u8, 0x04, 0x05, 0x06, 0x03] {
                    for (value, index) in [(0u16, 0xa1u16), (0x0000, 0x10a1), (0x7f00, 0xa1), (0x8000, 0x10a1), (0x5f00, 0), (0, 2), (0, 0)] {
                        for length in [0u16, 1, 2, 4, 26, 64, 129] {
                            let req = ControlRequest { request_type, request, value, index, length };
                            if let Some(reply) = constants.reply(&req) {
                                answered += 1;
                                assert_eq!(displaylink::ControlReply::In(reply), device.control(&req, &[]), "{req:?}");
                            }
                        }
                    }
                }
            }
            let get_descriptor = ControlRequest { request_type: 0x80, request: 0x06, value: 0x5f00, index: 0, length: 26 };
            assert_eq!(displaylink::ControlReply::In(constants.reply(&get_descriptor).unwrap()), device.control(&get_descriptor, &[]));
            assert!(answered > 50);
        }
    }
}
