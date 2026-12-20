//! Command line: flags, short names, defaults and validation, plus `--replay`.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use clap::Parser;

use crate::settings::{EncoderSettings, JpegInput, Subsampling};

/// TLS versions of a listener (`,tls`, `,tls1.2`, `,tls1.3`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TlsVersions {
    pub tls12: bool,
    pub tls13: bool,
}

impl TlsVersions {
    pub fn enabled(&self) -> bool {
        self.tls12 || self.tls13
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenOption {
    pub addr: SocketAddr,
    pub tls: TlsVersions,
}

/// `ip:port`, `[ipv6]:port`, or an address alone (port 0).
fn parse_endpoint(value: &str) -> Option<SocketAddr> {
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Some(addr);
    }
    let bare = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap_or(value);
    bare.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, 0))
}

pub fn parse_listen(value: &str) -> Result<ListenOption, String> {
    let mut parts = value.split(',');
    let endpoint = parts.next().unwrap_or_default();
    let addr = parse_endpoint(endpoint).ok_or_else(|| format!("Invalid IP endpoint: '{endpoint}'"))?;
    let mut tls = TlsVersions::default();
    for option in parts {
        if option.eq_ignore_ascii_case("tls") {
            tls.tls12 = true;
            tls.tls13 = true;
        } else if option.eq_ignore_ascii_case("tls1.2") {
            tls.tls12 = true;
        } else if option.eq_ignore_ascii_case("tls1.3") {
            tls.tls13 = true;
        } else {
            return Err(format!("Unknown listen option: '{option}'"));
        }
    }
    Ok(ListenOption { addr, tls })
}

fn parse_quality(value: &str) -> Result<u8, String> {
    let v: i64 = value.trim().parse().map_err(|_| format!("Cannot parse argument '{value}' for option '--jpeg-quality' as an integer."))?;
    if !(1..=100).contains(&v) {
        return Err("The JPEG quality must be between 1 and 100".to_owned());
    }
    Ok(v as u8)
}

fn parse_subsampling(value: &str) -> Result<Subsampling, String> {
    Subsampling::parse(value).ok_or_else(|| format!("Unknown subsampling: '{value}'"))
}

/// `yuv` or `rgbx`.
fn parse_jpeg_input(value: &str) -> Result<JpegInput, String> {
    JpegInput::parse(value).ok_or_else(|| format!("Unknown JPEG input: '{value}' (yuv or rgbx)"))
}

/// A positive rate (bit/s or fps) up to `max`.
fn parse_rate(value: &str, max: u32) -> Result<u32, String> {
    match value.trim().parse::<u32>() {
        Ok(v) if (1..=max).contains(&v) => Ok(v),
        _ => Err(format!("Expected a whole number from 1 to {max}, got '{value}'")),
    }
}

fn parse_bitrate(value: &str) -> Result<u32, String> {
    parse_rate(value, 100_000_000)
}

fn parse_fps(value: &str) -> Result<u32, String> {
    parse_rate(value, 120)
}

fn parse_decode_workers(value: &str) -> Result<u8, String> {
    let v: i64 = value.trim().parse().map_err(|_| format!("Cannot parse argument '{value}' for option '--decode-workers' as an integer."))?;
    if !(0..=8).contains(&v) {
        return Err("The decode worker count must be between 0 and 8".to_owned());
    }
    Ok(v as u8)
}

fn parse_setup_ap(value: &str) -> Result<String, String> {
    match crate::wifi::validate(value, "") {
        Some(error) => Err(error),
        None => Ok(value.to_owned()),
    }
}

fn parse_setup_ap_password(value: &str) -> Result<String, String> {
    match crate::wifi::validate("x", value) {
        _ if value.is_empty() => Err("Leave out --setup-ap-password for an open access point".into()),
        Some(error) => Err(error),
        None => Ok(value.to_owned()),
    }
}

fn parse_keyboard_layout(value: &str) -> Result<String, String> {
    crate::agent::layout::KeyboardLayout::load(&crate::assets::Assets::embedded(), value).map(|_| value.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

/// Bool options take an optional true/false argument (case-insensitive).
fn parse_bool(value: &str) -> Result<bool, String> {
    if value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(format!("Cannot parse argument '{value}' as true or false."))
    }
}

/// `<version> api <hash of the API types>`: `cargo xtask deploy --web` compares the hash.
fn version() -> &'static str {
    static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| format!("{} api {}", env!("CARGO_PKG_VERSION"), usbkvm_api::SOURCE_HASH));
    &VERSION
}

#[derive(Parser, Debug, Clone)]
#[command(name = "usbkvm", version = version(), about = "UsbKVM: KVM over IP on a Raspberry Pi Zero 2 W", disable_help_subcommand = true)]
pub struct Options {
    /// IP address and port to listen to. Options: tls,tls1.2,tls1.3
    #[arg(short = 'l', long = "listen", value_name = "address:port[,opt]", required_unless_present_any = ["self_test", "reload", "record_start"], num_args = 1.., action = clap::ArgAction::Append, value_parser = parse_listen)]
    pub listen: Vec<ListenOption>,

    /// ConfigFS path for the USB gadget, including the gadget name
    #[arg(long = "gadget", value_name = "path", default_value = "/sys/kernel/config/usb_gadget/usbkvm")]
    pub gadget: PathBuf,

    /// Name of the UDC to bind to [default: the first one in /sys/class/udc]
    #[arg(long = "udc")]
    pub udc: Option<String>,

    /// Bind to the UDC immediately
    #[arg(short = 'a', long = "attach")]
    pub attach: bool,

    /// File containing the TLS certificate, in DER or PEM format
    #[arg(short = 'c', long = "cert", value_name = "cert_path")]
    pub cert: Option<PathBuf>,

    /// File containing the TLS private key, in DER or PEM format
    #[arg(short = 'k', long = "cert-key", value_name = "key_path")]
    pub cert_key: Option<PathBuf>,

    /// Create the TLS certificate and key when both are missing or empty
    #[arg(long = "auto-create-cert", num_args = 0..=1, default_missing_value = "true", default_value = "false", value_parser = parse_bool)]
    pub auto_create_cert: bool,

    /// Redirect non-HTTPS requests to the configured HTTPS port
    #[arg(short = 'r', long = "https-redirect", num_args = 0..=1, default_missing_value = "true", default_value = "false", value_parser = parse_bool)]
    pub https_redirect: bool,

    /// Serve the assets from the specified path. Takes precedence over the embedded assets
    #[arg(long = "web-dir", value_name = "path")]
    pub web_dir: Option<PathBuf>,

    /// JPEG quality of the screen streams and screenshots when the client does not ask for one
    #[arg(long = "jpeg-quality", value_name = "1-100", default_value = "80", value_parser = parse_quality)]
    pub jpeg_quality: u8,

    /// JPEG chroma subsampling when the client does not ask for one
    #[arg(long = "jpeg-subsampling", value_name = "444|422|420|440|gray", default_value = "420", value_parser = parse_subsampling)]
    pub jpeg_subsampling: Subsampling,

    /// How pixels reach libjpeg-turbo: yuv (YCbCr planes built from RGB565, skipping one conversion; 444, 422, 420 and gray) or rgbx
    #[arg(long = "jpeg-input", value_name = "yuv|rgbx", default_value = "yuv", value_parser = parse_jpeg_input)]
    pub jpeg_input: JpegInput,

    /// on: when the host sends frame syncs, publish frames at them so viewers never get half a frame; off: publish as soon as a transfer is decoded
    #[arg(long = "frame-sync", value_name = "on|off", default_value = "on")]
    pub frame_sync: OnOff,

    /// Threads that decode DisplayLink transfers in parallel (applied in order on one more thread); 0 decodes each transfer on the USB receive thread
    #[arg(long = "decode-workers", value_name = "0-8", default_value = "3", value_parser = parse_decode_workers, allow_negative_numbers = true)]
    pub decode_workers: u8,

    /// on: offer the web UI an H.264 stream from the VideoCore encoder when it exists (the viewer falls back to JPEG without it)
    #[arg(long = "h264", value_name = "on|off", default_value = "on")]
    pub h264: OnOff,

    /// Rate control budget (VBR) of the H.264 stream
    #[arg(long = "h264-bitrate", value_name = "bit/s", default_value = "6000000", value_parser = parse_bitrate)]
    pub h264_bitrate: u32,

    /// Frame rate the H.264 rate control assumes (frames are only sent when the screen changes)
    #[arg(long = "h264-fps", value_name = "fps", default_value = "30", value_parser = parse_fps)]
    pub h264_fps: u32,

    /// Print IO and processing statistics
    #[arg(long = "statistics", num_args = 0..=1, default_missing_value = "true", default_value = "false", value_parser = parse_bool)]
    pub statistics: bool,

    /// Check that this build runs on this machine (the WebRTC cryptography in particular) and exit. Prints `restart-in-place` when the build can take over from a running daemon on `systemctl reload` (cargo xtask deploy checks both)
    #[arg(long = "self-test")]
    pub self_test: bool,

    /// Restart the running daemon with this process id in place, if it can be done without a USB re-plug, and exit (the unit's ExecReload: `systemctl reload usbkvm`). Fails, changing nothing, when the running build hands over in another version or the unit now starts the daemon differently; restart the service then
    #[arg(long = "reload", value_name = "pid")]
    pub reload: Option<u32>,

    /// Save the unit's files as this start of the service uses them, for `--reload`, and exit (the unit's ExecStartPre)
    #[arg(long = "record-start")]
    pub record_start: bool,

    /// Enable debug logging
    #[arg(long = "debug", num_args = 0..=1, default_missing_value = "true", default_value = "false", value_parser = parse_bool)]
    pub debug: bool,

    /// Let the web UI switch the mouse type (from its menu) and disconnect USB. Each one is a USB re-plug, and rapid re-plugs hung Windows in testing
    #[arg(long = "allow-replug", num_args = 0..=1, default_missing_value = "true", default_value = "false", value_parser = parse_bool)]
    pub allow_replug: bool,

    /// Another host name the server answers to (repeatable), besides its IP addresses, localhost, its own host name and `<host name>.local`. Requests for any other name get 421, so that no web page can reach it through a DNS name of its own
    #[arg(long = "allow-host", value_name = "name", action = clap::ArgAction::Append)]
    pub allow_host: Vec<String>,

    /// The host's keyboard layout, for text typed by agents and the web UI default: a file name in crates/webui/static/kvm/kbd (kbdus, kbdusx for US-International, kbdla, kbdsp, ...)
    #[arg(long = "keyboard-layout", value_name = "layout", default_value = crate::agent::layout::DEFAULT_LAYOUT, value_parser = parse_keyboard_layout)]
    pub keyboard_layout: String,

    /// Where the web UI's password is kept (a salted hash). There is none until one is set from the web UI; without this option it cannot be set
    #[arg(long = "password-file", value_name = "path")]
    pub password_file: Option<PathBuf>,

    /// NetworkManager's command line (nmcli): lets the web UI add and remove the Pi's Wi-Fi networks
    #[arg(long = "nmcli", value_name = "path")]
    pub nmcli: Option<PathBuf>,

    /// With --nmcli: when no saved Wi-Fi network has been connected for a minute, broadcast an access point with this name (the web UI at its usual name or 10.42.0.1), where a network can be added; the Pi tries it at once and comes back to the access point if it cannot join
    #[arg(long = "setup-ap", value_name = "ssid", requires = "nmcli", value_parser = parse_setup_ap)]
    pub setup_ap: Option<String>,

    /// The access point's WPA2 password (8 to 63 characters); without it the access point is an open network
    #[arg(long = "setup-ap-password", value_name = "password", requires = "setup_ap", value_parser = parse_setup_ap_password)]
    pub setup_ap_password: Option<String>,

    /// Run the whole pipeline from a DisplayLink recording (USBKVM_DL_RECORD format) instead of USB; no gadget is touched
    #[arg(long = "replay", value_name = "recording")]
    pub replay: Option<PathBuf>,
}

impl Options {
    /// JPEG settings for clients that do not ask for their own.
    pub fn encoder_settings(&self) -> EncoderSettings {
        EncoderSettings { quality: self.jpeg_quality, subsampling: self.jpeg_subsampling, input: self.jpeg_input }
    }

    /// The port of the first TLS listener, for `--https-redirect`.
    pub fn https_port(&self) -> Option<u16> {
        self.listen.iter().find(|l| l.tls.enabled()).map(|l| l.addr.port())
    }

    /// `--udc`, or the first UDC in /sys/class/udc ("No UDC found" when there is none).
    pub fn udc_name(&self) -> anyhow::Result<String> {
        if let Some(udc) = &self.udc {
            return Ok(udc.clone());
        }
        let mut names: Vec<String> = std::fs::read_dir("/sys/class/udc")
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        names.sort();
        names.into_iter().next().ok_or_else(|| anyhow::anyhow!("No UDC found"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, clap::Error> {
        Options::try_parse_from(std::iter::once("usbkvm").chain(args.iter().copied()))
    }

    #[test]
    fn production_command_line() {
        let o = parse(&[
            "--attach",
            "-l",
            "[::]:80",
            "-l",
            "[::]:443,tls",
            "--https-redirect",
            "--cert",
            "/etc/usbkvm/cert.pem",
            "--cert-key",
            "/etc/usbkvm/key.pem",
            "--auto-create-cert",
        ])
        .unwrap();
        assert!(o.attach && o.https_redirect && o.auto_create_cert);
        assert_eq!(o.listen.len(), 2);
        assert_eq!(o.listen[0].addr, "[::]:80".parse().unwrap());
        assert!(!o.listen[0].tls.enabled());
        assert_eq!(o.listen[1].tls, TlsVersions { tls12: true, tls13: true });
        assert_eq!(o.https_port(), Some(443));
        assert_eq!(o.gadget, PathBuf::from("/sys/kernel/config/usb_gadget/usbkvm"));
        assert_eq!(o.encoder_settings(), EncoderSettings::default());
        assert_eq!(o.decode_workers, 3);
        assert_eq!((o.h264, o.h264_bitrate, o.h264_fps), (OnOff::On, 6_000_000, 30));
        assert_eq!(o.frame_sync, OnOff::On);
        assert!(!o.statistics && !o.debug);
        assert!(!o.allow_replug);
        assert_eq!(o.keyboard_layout, "kbdus");
    }

    #[test]
    fn values_and_validation() {
        let o = parse(&[
            "-l",
            "0.0.0.0:8080",
            "127.0.0.1:8443,tls1.3",
            "--jpeg-quality",
            "55",
            "--jpeg-subsampling",
            "gray",
            "--jpeg-input",
            "rgbx",
            "--statistics",
            "true",
            "--debug",
            "false",
        ])
        .unwrap();
        assert_eq!(o.listen.len(), 2);
        assert_eq!(o.listen[1].tls, TlsVersions { tls12: false, tls13: true });
        let s = o.encoder_settings();
        assert_eq!((s.quality, s.subsampling, s.input), (55, Subsampling::Gray, JpegInput::Rgbx));
        assert!(o.statistics && !o.debug);

        assert!(parse(&[]).is_err()); // --listen is required
        assert!(parse(&["-l", "nope:80"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80,ssl"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--jpeg-quality", "0"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--jpeg-quality", "101"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--jpeg-subsampling", "411"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--decode-workers", "9"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--decode-workers", "-1"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--frame-sync", "maybe"]).is_err());
        assert!(parse(&["-l", "0.0.0.0:80", "--unknown"]).is_err());
        assert_eq!(parse(&["-l", "1.2.3.4"]).unwrap().listen[0].addr.port(), 0);
        let o = parse(&["-l", "0.0.0.0:80", "--keyboard-layout", "kbdusx", "--allow-replug"]).unwrap();
        assert_eq!((o.keyboard_layout.as_str(), o.allow_replug), ("kbdusx", true));
        assert!(parse(&["-l", "0.0.0.0:80", "--keyboard-layout", "nope"]).is_err());
    }
}
