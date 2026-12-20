//! Integration test on the Pi with a separate gadget that is never bound to a
//! UDC. It builds the daemon's gadget layout (ffs + hid.bkb, hid.bms,
//! hid.cms) under the name `rstest`, mounts its FunctionFS at
//! `/dev/rstest-ffs`, writes the ep0 descriptors and strings, sets up the AIO
//! reader on ep1, checks that no events arrive, then removes everything and
//! checks that nothing is left. It never writes to a UDC, `/sys/class/udc` or
//! another gadget.
//!
//! Run as root: `sudo nice -n 19 ./rstest`.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rstest runs on Linux only");
}

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(imp::run());
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::os::unix::thread::JoinHandleExt;
    use std::path::Path;
    use std::time::Duration;
    use usbg::aio::BulkReader;
    use usbg::configfs::{DeviceIds, Gadget, HidConfig};
    use usbg::desc::{self, Descriptor, EndpointDescriptor, InterfaceDescriptor};
    use usbg::ffs::{self, ControlHandler, Direction, Ep0, Setup};
    use usbg::{devutils, hid, udc};

    const GADGET: &str = "rstest";
    /// FunctionFS instance names are global: `dl` belongs to the live gadget.
    const FFS_INSTANCE: &str = "rstdl";
    const MOUNT: &str = "/dev/rstest-ffs";
    const LIVE_GADGET: &str = "usbkvm";

    struct Report {
        failures: usize,
    }

    impl Report {
        fn check(&mut self, what: &str, ok: bool, detail: impl std::fmt::Display) {
            if ok {
                println!("ok    {what}: {detail}");
            } else {
                println!("FAIL  {what}: {detail}");
                self.failures += 1;
            }
        }

        fn result<T: std::fmt::Debug>(&mut self, what: &str, r: io::Result<T>) -> Option<T> {
            match r {
                Ok(v) => {
                    println!("ok    {what}: {v:?}");
                    Some(v)
                }
                Err(e) => {
                    println!("FAIL  {what}: {e}");
                    self.failures += 1;
                    None
                }
            }
        }
    }

    /// DisplayLink vendor descriptor 0x5f laid out as the daemon sends it.
    fn vendor_descriptor(w: u32, h: u32, pixels: u32) -> Vec<u8> {
        let mut v = vec![26u8, 0x5f, 0x01, 0x00, 24];
        for (key, val) in [(0x0200u16, pixels), (0x0201, w), (0x0202, h)] {
            v.extend_from_slice(&key.to_le_bytes());
            v.push(4);
            v.extend_from_slice(&val.to_le_bytes());
        }
        v
    }

    struct NoRequests;

    impl ControlHandler for NoRequests {
        fn setup(&mut self, s: &mut Setup<'_>) -> io::Result<()> {
            println!("FAIL  unexpected SETUP {:?}", s.request());
            Ok(())
        }
    }

    extern "C" fn on_signal(_: libc::c_int) {}

    fn install_sigusr1() {
        // SAFETY: plain sigaction with an empty handler and no SA_RESTART, so
        // a blocked syscall returns EINTR.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
        }
    }

    fn live_snapshot() -> (String, String) {
        let udc_name = std::fs::read_to_string(Path::new("/sys/kernel/config/usb_gadget").join(LIVE_GADGET).join("UDC"))
            .unwrap_or_else(|e| format!("<{e}>"))
            .trim_end()
            .to_owned();
        let state = std::fs::read_to_string("/sys/class/udc/3f980000.usb/state").unwrap_or_else(|e| format!("<{e}>")).trim_end().to_owned();
        (udc_name, state)
    }

    fn teardown(g: &Gadget, r: &mut Report) {
        let mounts = devutils::read_mounts().unwrap_or_default();
        for m in devutils::ffs_mounts(&mounts, FFS_INSTANCE) {
            r.result(&format!("umount {}", m.display()), devutils::umount(&m));
        }
        if g.exists() {
            r.result("remove gadget", g.remove());
        }
        if Path::new(MOUNT).exists() {
            r.result("rmdir mount point", std::fs::remove_dir(MOUNT));
        }
    }

    fn hid_cycle(g: &Gadget, name: &str, cfg: &HidConfig<'_>, keep: bool, r: &mut Report) -> bool {
        let f = g.hid(name);
        if r.result(&format!("mkdir hid.{name}"), f.ensure_created()).is_none() {
            return false;
        }
        r.result(&format!("configure hid.{name}"), f.configure(cfg));
        if let Some((sub, proto, no_out, len, desc)) = r.result(&format!("read back hid.{name}"), f.read_config()) {
            r.check(
                &format!("hid.{name} attributes"),
                sub == cfg.subclass && proto == cfg.protocol && no_out == cfg.no_out_endpoint && len == cfg.report_length && desc == cfg.report_desc,
                format!("subclass {sub} protocol {proto} no_out {no_out} len {len} desc {} bytes", desc.len()),
            );
        }
        let c = g.config("c.1");
        r.result(&format!("link hid.{name}"), c.link(&f));
        if let Some(Some((ma, mi))) = r.result(&format!("hid.{name} dev"), f.dev()) {
            let node = devutils::find_dev_path(ma, mi);
            r.check(&format!("hid.{name} has no /dev node while unbound"), matches!(node, Ok(None)), format!("{node:?}"));
        }
        if !keep {
            r.result(&format!("unlink hid.{name}"), c.unlink(&f));
            r.result(&format!("rmdir hid.{name}"), f.remove());
        }
        true
    }

    fn body(g: &Gadget, r: &mut Report) {
        r.result("mkdir gadget", g.ensure_created());
        r.result("set ids", g.set_ids(&DeviceIds::USBKVM));
        r.check("ids read back", g.ids().ok() == Some(DeviceIds::USBKVM), format!("{:x?}", g.ids().ok()));
        r.result("device strings", g.set_strings(0x409, "UsbKVM", "UsbKVM", "123456"));
        let c = g.config("c.1");
        r.result("mkdir c.1", c.ensure_created());
        r.result("unlink all", c.unlink_all());
        r.result("MaxPower 500", c.set_max_power(500));
        r.result("bmAttributes 0x80", c.set_attributes(0x80));
        r.check("config read back", c.max_power().ok() == Some(500) && c.attributes().ok() == Some(0x80), "500 mA, 0x80");
        r.result("config string", c.set_string(0x409, "c.1"));

        let ffs_fn = g.ffs(FFS_INSTANCE);
        r.result("mkdir ffs", ffs_fn.ensure_created());
        r.result("mount functionfs", devutils::mount_functionfs(FFS_INSTANCE, Path::new(MOUNT)));
        r.result("mount again (EBUSY is ok)", devutils::mount_functionfs(FFS_INSTANCE, Path::new(MOUNT)));
        let mounts = devutils::read_mounts().unwrap_or_default();
        r.check("mounted", devutils::ffs_mounts(&mounts, FFS_INSTANCE) == vec![Path::new(MOUNT).to_path_buf()], MOUNT);

        // f_hid has 4 minors in total and the live gadget holds 3, so the
        // HID functions are exercised one at a time.
        let composite = hid::composite_mouse_descriptor();
        hid_cycle(g, "bms", &HidConfig::boot_mouse(), false, r);
        hid_cycle(g, "cms", &HidConfig::composite_mouse(&composite), false, r);
        hid_cycle(g, "bkb", &HidConfig::boot_keyboard(), true, r);
        let extra = g.hid("cms");
        let e = extra.ensure_created();
        r.check(
            "second concurrent HID function",
            true,
            match &e {
                Ok(()) => "created (spare minors available)".to_owned(),
                Err(err) => {
                    format!("refused as expected with 3 minors used by {LIVE_GADGET}: {err}")
                }
            },
        );
        if e.is_ok() {
            r.result("rmdir extra hid.cms", extra.remove());
        }

        r.result("link ffs", c.link(&ffs_fn));
        let linked = c.linked().unwrap_or_default();
        r.check("links", linked == ["ffs.rstdl", "hid.bkb"], format!("{linked:?}"));

        let mut ep0 = match Ep0::open(Path::new(MOUNT)) {
            Ok(e) => {
                r.check("open ep0", true, MOUNT);
                e
            }
            Err(e) => return r.check("open ep0", false, e),
        };
        r.check("ffs not ready before descriptors", ffs_fn.ffs_ready().ok() == Some(false), "ready 0");

        let iface = Descriptor::from(InterfaceDescriptor { num_endpoints: 1, interface_class: 0xff, interface_string_index: 1, ..Default::default() });
        let ep1 = Descriptor::from(EndpointDescriptor { endpoint_address: 1, attributes: 0x02, max_packet_size: 512, interval: 0 });
        let vendor = Descriptor::from_bytes(&vendor_descriptor(1920, 1080, 1920 * 1080)).unwrap();
        let fl = desc::flags::CONFIG0_SETUP | desc::flags::ALL_CTRL_RECIP;
        let with_vendor = [iface.clone(), vendor, ep1.clone()];
        let without = [iface, ep1];
        let primary = desc::descriptors_blob(&with_vendor, &with_vendor, &[], fl).unwrap();
        let fallback = desc::descriptors_blob(&without, &without, &[], fl).unwrap();
        if let Some(v) = r.result("write descriptors (vendor 0x5f, EINVAL fallback)", ep0.write_descriptors_with_fallback(&primary, &fallback)) {
            println!("info  vendor descriptor accepted by the kernel: {v}");
        }
        let strings = desc::strings_blob(0x409, &["UsbKVM", "UsbKVM", "123456"]).unwrap();
        r.result("write strings", ep0.write_strings(&strings));
        r.check("ffs ready", ffs_fn.ffs_ready().ok() == Some(true), "ready 1");
        r.check("ep1 exists", Path::new(MOUNT).join("ep1").exists(), format!("{MOUNT}/ep1"));

        let mut h = NoRequests;
        let n = ep0.process(&mut h, Some(Duration::from_millis(300)));
        r.check("no ep0 events without a UDC", matches!(n, Ok(0)), format!("{n:?}"));
        r.check("state", ep0.state() == ffs::FfsState::default(), format!("{:?}", ep0.state()));

        // Non-blocking ep1: io_submit accepts all 8 reads and each completes
        // at once with EAGAIN (the endpoint is not enabled); next() reaps one,
        // resubmits it and reports the error, so 8 stay accounted for.
        match ffs::open_ep(Path::new(MOUNT), 1, Direction::Out, true).and_then(BulkReader::displaylink) {
            Err(e) => r.check("non-blocking reader", false, e),
            Ok(mut rd) => {
                r.check("BulkReader 8 x 2 MiB on ep1", rd.queued_target() == 8, "set up");
                let e = rd.submit();
                r.check("submit 8 reads (non-blocking)", e.is_ok() && rd.queued() == 8, format!("{e:?}, queued {}", rd.queued()));
                let n = rd.next(Some(Duration::from_millis(50))).map(|t| t.map(|t| t.len()));
                r.check(
                    "failed read reported and resubmitted",
                    n.as_ref().err().and_then(|e| e.raw_os_error()) == Some(libc::EAGAIN) && rd.queued() == 8,
                    format!("{n:?}, queued {}, {:?}", rd.queued(), rd.stats()),
                );
            }
        }

        // Blocking ep1: FunctionFS waits inside io_submit until the host
        // enables the endpoint. A signal ends the wait; the interrupted reads
        // complete with EINTR and are reaped and resubmitted by next().
        install_sigusr1();
        if let Some(file) = r.result("open ep1 blocking", ffs::open_ep(Path::new(MOUNT), 1, Direction::Out, false)) {
            let t = std::thread::spawn(move || {
                let mut rd = BulkReader::displaylink(file)?;
                let e = rd.submit();
                Ok::<_, io::Error>((e, rd.queued()))
            });
            std::thread::sleep(Duration::from_millis(700));
            r.check("io_submit waits for the endpoint to be enabled", !t.is_finished(), "still blocked after 700 ms");
            // SAFETY: the thread is alive (checked above) and handles SIGUSR1.
            unsafe { libc::pthread_kill(t.as_pthread_t(), libc::SIGUSR1) };
            match t.join() {
                Ok(Ok((e, queued))) => r.check("interrupted submit, reader dropped (io_destroy)", e.is_ok() && queued == 8, format!("{e:?}, queued {queued}")),
                Ok(Err(e)) => r.check("blocking reader", false, e),
                Err(_) => r.check("blocking reader", false, "thread panicked"),
            }
        }

        drop(ep0);
        r.result("unlink ffs", c.unlink(&ffs_fn));
    }

    pub fn run() -> i32 {
        let mut r = Report { failures: 0 };
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("run as root");
            return 2;
        }
        let before = live_snapshot();
        let gadgets_before = Gadget::list(Path::new(usbg::configfs::GADGETS_PATH)).unwrap_or_default();
        println!("info  live gadget before: UDC {:?}, state {:?}", before.0, before.1);
        println!("info  UDCs: {:?}", udc::names());

        let g = Gadget::named(GADGET);
        assert_ne!(g.path(), Gadget::named(LIVE_GADGET).path());
        if g.exists() || Path::new(MOUNT).exists() {
            println!("info  leftovers from an earlier run, removing them");
            teardown(&g, &mut r);
        }

        body(&g, &mut r);
        teardown(&g, &mut r);

        r.check("gadget removed", !g.exists(), g.path().display());
        let mounts = devutils::read_mounts().unwrap_or_default();
        r.check("nothing mounted", devutils::ffs_mounts(&mounts, FFS_INSTANCE).is_empty(), FFS_INSTANCE);
        r.check("mount point removed", !Path::new(MOUNT).exists(), MOUNT);
        let gadgets_after = Gadget::list(Path::new(usbg::configfs::GADGETS_PATH)).unwrap_or_default();
        r.check("gadget list unchanged", gadgets_after == gadgets_before, format!("{gadgets_after:?}"));
        let after = live_snapshot();
        println!("info  live gadget after: UDC {:?}, state {:?}", after.0, after.1);
        r.check("live gadget untouched", after == before, format!("{after:?}"));

        println!("{} failure(s)", r.failures);
        (r.failures > 0) as i32
    }
}
