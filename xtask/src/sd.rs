//! `cargo xtask prepare-sd BOOTFS_DIR USBKVM_BINARY`: prepares a freshly written Raspberry
//! Pi OS (Trixie or later, with cloud-init) boot partition so the Pi installs and starts
//! UsbKVM on its first boot. No Wi-Fi network is saved: the Pi starts its setup access
//! point, where the web UI adds one.
//!
//! Environment:
//! - PI_USER, PI_PASSWORD: login user (sudo without password)
//! - SSH_PUBKEY_FILE: public key allowed to SSH in
//! - PI_HOSTNAME: defaults to usbkvm
//! - WIFI_COUNTRY: regulatory domain, a two-letter country code such as US or DE
//! - PI_TIMEZONE: defaults to Etc/UTC
//! - USBKVM_ARGS: extra daemon options, such as `--keyboard-layout kbdusx` (see [`local_dropin`])
//!
//! They can also go in the git-ignored `.env` at the repository root (see `.env.example`).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::deploy::UNITS;
use crate::{Res, repo};

fn env(name: &str) -> Res<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty()).ok_or_else(|| format!("{name} is not set"))
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

/// A YAML single-quoted scalar.
fn yq(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// SHA-512 crypt hash of the login password (`openssl passwd -6`).
fn password_hash(password: &str) -> Res<String> {
    let mut openssl =
        Command::new("openssl").args(["passwd", "-6", "-stdin"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map_err(|e| format!("openssl: {e}"))?;
    openssl.stdin.take().expect("stdin").write_all(password.as_bytes()).map_err(|e| e.to_string())?;
    let output = openssl.wait_with_output().map_err(|e| format!("openssl: {e}"))?;
    let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || !hash.starts_with("$6$") {
        return Err("openssl passwd -6 failed: it needs OpenSSL (on macOS `brew install openssl`; the system's LibreSSL has no -6)".into());
    }
    Ok(hash)
}

/// Raspberry Pi OS's config.txt for UsbKVM, also applied by `cargo xtask deploy`: the single
/// USB data port works as a device (gadget), not as a host, and the parts a headless KVM
/// does not use stay off (Bluetooth, analog audio, camera and display probing).
pub fn boot_config(config: &str) -> String {
    let mut out = String::new();
    for line in config.lines() {
        out += match line.trim() {
            "dtparam=audio=on" => "dtparam=audio=off",
            "camera_auto_detect=1" => "camera_auto_detect=0",
            "display_auto_detect=1" => "display_auto_detect=0",
            _ => line,
        };
        out.push('\n');
    }
    let missing: Vec<&str> =
        ["dtoverlay=dwc2,dr_mode=peripheral", "dtoverlay=disable-bt"].into_iter().filter(|want| !config.lines().any(|l| l.trim() == *want)).collect();
    if !missing.is_empty() {
        out += &format!("\n[all]\n{}\n", missing.join("\n"));
    }
    out
}

/// The drop-in that gives the daemon this machine's extra options (`$USBKVM_ARGS` in
/// usbkvm.service), written by `prepare-sd` and `deploy`.
pub const LOCAL_DROPIN: &str = "/etc/systemd/system/usbkvm.service.d/local.conf";

/// The content of [`LOCAL_DROPIN`] from `USBKVM_ARGS` (options separated by spaces, which
/// systemd splits), or `None` when it is not set.
pub fn local_dropin() -> Res<Option<String>> {
    let args = std::env::var("USBKVM_ARGS").unwrap_or_default();
    let args = args.trim();
    if args.is_empty() {
        return Ok(None);
    }
    if args.chars().any(|c| c.is_control() || matches!(c, '"' | '\'' | '\\' | '%' | '$')) {
        return Err("USBKVM_ARGS: options separated by spaces, without quotes, backslashes, % or $".into());
    }
    Ok(Some(format!("[Service]\nEnvironment=\"USBKVM_ARGS={args}\"\n")))
}

fn write(path: &Path, content: &str) -> Res<()> {
    std::fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))
}

/// The cloud-init configuration of the first boot; `hash` is the login password's, `dropin`
/// the content of [`LOCAL_DROPIN`].
fn user_data(hostname: &str, timezone: &str, user: &str, hash: &str, pubkey: &str, country: &str, dropin: Option<&str>) -> String {
    let dropin = match dropin {
        Some(conf) => format!("  - path: {LOCAL_DROPIN}\n    content: |\n{}", conf.lines().map(|l| format!("      {l}\n")).collect::<String>()),
        None => String::new(),
    };
    format!(
        r#"#cloud-config
hostname: {hostname}
manage_etc_hosts: true
timezone: {timezone}
ssh_pwauth: false

users:
  - name: {user}
    groups: [sudo, adm, video, plugdev, netdev]
    shell: /bin/bash
    sudo: ALL=(ALL) NOPASSWD:ALL
    lock_passwd: false
    passwd: {}
    ssh_authorized_keys:
      - {}

write_files:
  - path: /etc/modules-load.d/usb-gadget.conf
    content: |
      libcomposite
{dropin}
runcmd:
  - [install, -m, "0755", /boot/firmware/usbkvm, /usr/bin/usbkvm]
  - [install, -m, "0644", /boot/firmware/usbkvm.service, /boot/firmware/usbkvm-recover.service, /boot/firmware/usbkvm-recover.timer, /boot/firmware/usbkvm-cpufreq.service, /etc/systemd/system/]
  - [install, -D, -m, "0644", /boot/firmware/usbkvm-watchdog.conf, /etc/systemd/system.conf.d/usbkvm-watchdog.conf]
  - [install, -D, -m, "0644", /boot/firmware/usbkvm-sysctl.conf, /etc/sysctl.d/99-usbkvm.conf]
  - [rm, -f, /boot/firmware/usbkvm, /boot/firmware/usbkvm.service, /boot/firmware/usbkvm-recover.service, /boot/firmware/usbkvm-recover.timer, /boot/firmware/usbkvm-cpufreq.service, /boot/firmware/usbkvm-watchdog.conf, /boot/firmware/usbkvm-sysctl.conf]
  - [sysctl, -p, /etc/sysctl.d/99-usbkvm.conf]
  - [modprobe, libcomposite]
  - [systemctl, daemon-reexec]
  # Sets the regulatory domain and lifts the rfkill block Raspberry Pi OS keeps on the Wi-Fi
  # until a country is set, so the setup access point can start.
  - [raspi-config, nonint, do_wifi_country, {}]
  - [systemctl, enable, --now, ssh, usbkvm, usbkvm-recover.timer, usbkvm-cpufreq]
  # Nothing uses Bluetooth (config.txt turns it off with disable-bt).
  - [systemctl, disable, --now, bluetooth]
  # cloud-init only matters on this first boot; it costs about 6 s on every later one.
  - [touch, /etc/cloud/cloud-init.disabled]
  # The login hash stays on the FAT boot partition otherwise.
  - [rm, -f, /boot/firmware/network-config, /boot/firmware/user-data, /boot/firmware/meta-data]
"#,
        yq(hash),
        yq(pubkey),
        yq(country)
    )
}

pub fn run(args: &[String]) -> Res<()> {
    let [boot, binary] = args else {
        return Err("usage: cargo xtask prepare-sd BOOTFS_DIR USBKVM_BINARY".into());
    };
    let (boot, binary) = (Path::new(boot), Path::new(binary));
    let (user, password, pubkey_file) = (env("PI_USER")?, env("PI_PASSWORD")?, env("SSH_PUBKEY_FILE")?);
    let hostname = env_or("PI_HOSTNAME", "usbkvm");
    let country = env("WIFI_COUNTRY")?;
    let timezone = env_or("PI_TIMEZONE", "Etc/UTC");
    let dropin = local_dropin()?;

    if !boot.join("config.txt").is_file() || !boot.join("meta-data").is_file() {
        return Err(format!("{} does not look like a Raspberry Pi OS boot partition with cloud-init", boot.display()));
    }
    let hash = password_hash(&password)?;
    let pubkey = std::fs::read_to_string(&pubkey_file).map_err(|e| format!("{pubkey_file}: {e}"))?.trim_end_matches('\n').to_owned();

    std::fs::copy(binary, boot.join("usbkvm")).map_err(|e| format!("{}: {e}", binary.display()))?;
    for unit in UNITS {
        std::fs::copy(repo().join("systemd").join(unit), boot.join(unit)).map_err(|e| format!("{unit}: {e}"))?;
    }
    write(&boot.join("ssh"), "")?;

    let config = std::fs::read_to_string(boot.join("config.txt")).map_err(|e| format!("config.txt: {e}"))?;
    write(&boot.join("config.txt"), &boot_config(&config))?;

    let stamp = Command::new("date").arg("+%Y%m%d%H%M%S").output().map_err(|e| format!("date: {e}"))?;
    write(&boot.join("meta-data"), &format!("dsmode: local\ninstance_id: {hostname}-{}\n", String::from_utf8_lossy(&stamp.stdout).trim()))?;

    write(&boot.join("user-data"), &user_data(&hostname, &timezone, &user, &hash, &pubkey, &country, dropin.as_deref()))?;

    // macOS writes ._ files (extended attributes) next to each file on FAT.
    let _ = Command::new("dot_clean").arg("-m").arg(boot).stderr(Stdio::null()).status();
    let _ = Command::new("sync").status();
    println!("Boot partition ready: {} (hostname {hostname})", boot.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_config_turns_off_unused_parts_once() {
        let stock = "dtparam=audio=on\ncamera_auto_detect=1\ndisplay_auto_detect=1\ndtoverlay=vc4-kms-v3d\n[all]\n";
        let once = boot_config(stock);
        assert_eq!(
            once,
            "dtparam=audio=off\ncamera_auto_detect=0\ndisplay_auto_detect=0\ndtoverlay=vc4-kms-v3d\n[all]\n\n[all]\ndtoverlay=dwc2,dr_mode=peripheral\ndtoverlay=disable-bt\n"
        );
        assert_eq!(boot_config(&once), once);
        // A Pi prepared before disable-bt only gets that line.
        let older = "dtparam=audio=off\n[all]\ndtoverlay=dwc2,dr_mode=peripheral\n";
        assert_eq!(boot_config(older), format!("{older}\n[all]\ndtoverlay=disable-bt\n"));
    }

    /// Every file copied to the boot partition is installed and removed from it, and what the
    /// daemon needs is in place before it starts.
    #[test]
    fn first_boot_installs_every_file_before_the_service_starts() {
        let user_data = user_data("usbkvm", "Etc/UTC", "pi", "$6$x", "ssh-ed25519 AAAA", "DE", None);
        let line = |start: &str| user_data.lines().position(|l| l.trim_start().starts_with(start)).unwrap_or_else(|| panic!("no {start} in\n{user_data}"));
        let (removed, started) = (line("- [rm, -f, /boot/firmware/usbkvm,"), line("- [systemctl, enable, --now, ssh, usbkvm,"));
        for file in UNITS.into_iter().chain(["usbkvm"]) {
            let path = format!("/boot/firmware/{file}");
            let uses: Vec<usize> = (0..).zip(user_data.lines()).filter(|(_, l)| l.split([' ', ',', ']']).any(|word| word == path)).map(|(n, _)| n).collect();
            assert!(matches!(uses[..], [install, remove] if install < removed && remove == removed), "{file}: lines {uses:?}");
        }
        // After Raspberry Pi OS's 98-rpi.conf, which sets the same key.
        assert!(
            line("- [install, -D, -m, \"0644\", /boot/firmware/usbkvm-sysctl.conf, /etc/sysctl.d/99-usbkvm.conf]")
                < line("- [sysctl, -p, /etc/sysctl.d/99-usbkvm.conf]")
        );
        assert!(line("- [sysctl, -p, /etc/sysctl.d/99-usbkvm.conf]") < started);
    }
}
