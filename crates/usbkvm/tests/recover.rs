//! The two checks of `systemd/usbkvm-recover.service`, taken from the unit as systemd reads
//! them and run with `sh` on a temporary tree instead of `/sys`, `/run`, `/var/lib` and
//! `/proc/uptime`, with stand-ins for the commands that ask the system or reboot it.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const UNIT: &str = include_str!("../../../systemd/usbkvm-recover.service");
const REBOOT: &str = "systemctl reboot --force --force";

/// The scripts of the unit's `ExecStart=[-]/bin/sh -c '...'` lines (USB, then Wi-Fi). They may
/// hold nothing systemd would change besides `$$` and `%%`.
fn scripts() -> [String; 2] {
    let unit = UNIT.replace("\\\n", " ");
    let scripts: Vec<String> = unit
        .lines()
        .filter_map(|l| l.strip_prefix("ExecStart="))
        .map(|l| {
            let script = l.trim_start_matches('-').strip_prefix("/bin/sh -c '").and_then(|s| s.strip_suffix('\'')).expect("a quoted script");
            let plain = script.replace("$$", "").replace("%%", "");
            assert!(!plain.contains(['$', '%', '\\', '\'']), "systemd would change it: {script}");
            script.replace("$$", "$").replace("%%", "%")
        })
        .collect();
    scripts.try_into().expect("two checks")
}

/// A Pi: its files, and `log` with what the stand-ins were asked.
struct Pi {
    root: PathBuf,
}

impl Pi {
    /// The gadget bound, the controller "not attached" and no Wi-Fi connection.
    fn new(name: &str) -> Pi {
        let pi = Pi { root: common::temp_dir(&format!("recover-{name}")) };
        for dir in ["bin", "run", "lib", "udc/3f980000.usb"] {
            std::fs::create_dir_all(pi.root.join(dir)).unwrap();
        }
        pi.write("udc/3f980000.usb/state", "not attached\n");
        pi.write("udc/3f980000.usb/function", "usbkvm\n");
        pi.write("journal", "");
        pi.write("radio", "enabled");
        pi.write("devices", "wifi:disconnected\nloopback:connected (externally)\n");
        let root = pi.root.display();
        pi.command("systemctl", &format!("echo \"systemctl $*\" >> {root}/log"));
        pi.command("sync", ":");
        pi.command("dmesg", "echo kernel");
        // Only the kernel's messages with the time since the boot: the wall clock may have
        // been stepped since.
        pi.command("journalctl", &format!("case \"$*\" in *--since*) exit 1;; \"-k \"*\"-o short-monotonic\"*) cat {root}/journal;; *) exit 1;; esac"));
        pi.command(
            "nmcli",
            &format!(
                "echo nmcli >> {root}/nmcli; [ -f {root}/devices ] || exit 8; case \"$*\" in \"radio wifi\") cat {root}/radio;; *) cat {root}/devices;; esac"
            ),
        );
        pi
    }

    fn command(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write(&self, file: &str, content: &str) {
        std::fs::write(self.root.join(file), content).unwrap();
    }

    fn remove(&self, file: &str) {
        std::fs::remove_file(self.root.join(file)).unwrap();
    }

    fn exists(&self, file: &str) -> bool {
        self.root.join(file).exists()
    }

    /// The host enumerated the device `uptime` seconds after the boot.
    fn enumerated(&self, uptime: u32) {
        self.write(
            "journal",
            &format!(
                "[    1.000000] pi kernel: Booting Linux\n[{uptime:5}.123456] pi kernel: dwc2 3f980000.usb: new device is high-speed\n[{uptime:5}.234567] pi kernel: dwc2 3f980000.usb: new address 5\n"
            ),
        );
    }

    /// Runs a check at `uptime`; whether it rebooted the Pi.
    fn run(&self, script: &str, uptime: u32) -> bool {
        self.write("uptime", &format!("{uptime}.50 100.00\n"));
        let path = |p: &str| self.root.join(p).display().to_string();
        let script = script
            .replace("/sys/class/udc", &path("udc"))
            .replace("/run/", &path("run/"))
            .replace("/var/lib/", &path("lib/"))
            .replace("/proc/uptime", &path("uptime"));
        assert!(!["/sys", "/proc", "/var/lib", "bin/"].iter().any(|p| script.contains(p)), "outside the tree: {script}");
        let path = format!("{}:{}", path("bin"), std::env::var("PATH").unwrap());
        let output = Command::new("sh").args(["-c", &script]).env("PATH", path).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let log = std::fs::read_to_string(self.root.join("log")).unwrap_or_default();
        let _ = std::fs::remove_file(self.root.join("log"));
        assert!(log.is_empty() || log.trim() == REBOOT, "{log}");
        !log.is_empty()
    }
}

impl Drop for Pi {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn unix_time() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

#[test]
fn a_wedged_controller_reboots_the_pi() {
    let [usb, _] = scripts();
    let pi = Pi::new("wedged");
    pi.enumerated(980);
    assert!(!pi.run(&usb, 1000));
    assert!(!pi.run(&usb, 1020));
    assert!(pi.run(&usb, 1030));
    // At most every 10 minutes.
    assert!(!pi.run(&usb, 1040));
    pi.write("lib/usbkvm-recover.last", &format!("{}\n", unix_time() - 700));
    assert!(pi.run(&usb, 1050));
    // Not at all when that time cannot be kept (a read-only card): it would do so again and
    // again.
    pi.remove("lib/usbkvm-recover.last");
    std::fs::create_dir(pi.root.join("lib/usbkvm-recover.last")).unwrap();
    assert!(!pi.run(&usb, 1060));
}

#[test]
fn an_attached_device_starts_the_wait_again() {
    let [usb, _] = scripts();
    let pi = Pi::new("attached");
    pi.enumerated(980);
    assert!(!pi.run(&usb, 1000));
    pi.write("udc/3f980000.usb/state", "configured\n");
    assert!(!pi.run(&usb, 1030));
    pi.write("udc/3f980000.usb/state", "not attached\n");
    assert!(!pi.run(&usb, 1040));
    assert!(!pi.run(&usb, 1060));
    assert!(pi.run(&usb, 1070));
}

#[test]
fn a_pi_without_a_host_is_left_alone() {
    let [usb, _] = scripts();
    let pi = Pi::new("no-host");
    assert!(!pi.run(&usb, 1000));
    assert!(!pi.run(&usb, 1100));
    // Enumerated more than 15 minutes ago.
    pi.enumerated(199);
    assert!(!pi.run(&usb, 1100));
    pi.enumerated(200);
    assert!(pi.run(&usb, 1100));
}

#[test]
fn a_device_detached_on_purpose_is_left_alone() {
    let [usb, _] = scripts();
    let pi = Pi::new("on-purpose");
    pi.enumerated(980);
    // The service stopped (or crashing over and over): no gadget on the controller.
    assert!(!pi.run(&usb, 1000));
    pi.write("udc/3f980000.usb/function", "");
    assert!(!pi.run(&usb, 1040));
    assert!(!pi.run(&usb, 1080));
    // Started again: the wait starts again.
    pi.write("udc/3f980000.usb/function", "usbkvm\n");
    assert!(!pi.run(&usb, 1090));
    // Disconnected from the web UI.
    pi.write("run/usbkvm.detached", "");
    assert!(!pi.run(&usb, 1120));
    assert!(!pi.run(&usb, 1160));
    pi.remove("run/usbkvm.detached");
    assert!(!pi.run(&usb, 1170));
    assert!(pi.run(&usb, 1200));
    // The web UI's side of it.
    #[cfg(target_os = "linux")]
    assert!(usb.contains(usbkvm::usb::DETACHED));
    // No controller at all.
    std::fs::remove_dir_all(pi.root.join("udc")).unwrap();
    assert!(!pi.run(&usb, 1300));
}

#[test]
fn a_lost_wifi_reboots_the_pi() {
    let [_, wifi] = scripts();
    let pi = Pi::new("wifi");
    assert!(!pi.run(&wifi, 100));
    assert!(!pi.run(&wifi, 390));
    assert!(pi.run(&wifi, 400));
    assert!(std::fs::read_to_string(pi.root.join("lib/usbkvm-recover.wifi.log")).unwrap().contains("kernel"));
    // Still down after that reboot: again only after an hour.
    pi.remove("run/usbkvm-recover.wifi.since");
    assert!(!pi.run(&wifi, 100));
    assert!(!pi.run(&wifi, 3599));
    assert!(pi.run(&wifi, 3600));
    // Back: the next loss counts from the start.
    pi.write("devices", "wifi:connected\nloopback:connected (externally)\n");
    assert!(!pi.run(&wifi, 3700));
    assert!(!pi.exists("lib/usbkvm-recover.wifi.rebooted"));
    pi.write("devices", "wifi:connecting (getting IP configuration)\n");
    assert!(!pi.run(&wifi, 3710));
    assert!(!pi.run(&wifi, 4000));
    assert!(pi.run(&wifi, 4010));
}

#[test]
fn a_pi_that_needs_no_wifi_is_left_alone() {
    let [_, wifi] = scripts();
    let pi = Pi::new("no-wifi");
    let later = |change: &dyn Fn()| {
        assert!(!pi.run(&wifi, 1000));
        change();
        assert!(!pi.run(&wifi, 1400));
        assert!(!pi.exists("run/usbkvm-recover.wifi.since"));
    };
    later(&|| pi.write("radio", "disabled"));
    pi.write("radio", "enabled");
    later(&|| pi.write("devices", "ethernet:connected\nwifi:disconnected\n"));
    pi.write("devices", "wifi:disconnected\n");
    // NetworkManager not running.
    later(&|| pi.remove("devices"));
}

#[test]
fn a_connected_wifi_costs_one_nmcli() {
    let [_, wifi] = scripts();
    let pi = Pi::new("nmcli");
    pi.write("devices", "wifi:connected\n");
    assert!(!pi.run(&wifi, 1000));
    assert_eq!(std::fs::read_to_string(pi.root.join("nmcli")).unwrap(), "nmcli\n");
}
