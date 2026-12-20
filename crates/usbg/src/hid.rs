//! HID report descriptors, plus the `/dev/hidgN` writer and the keyboard
//! LED reader.
//!
//! Descriptor bytes are pure and testable anywhere.

/// Report descriptors, as exposed to the host
/// (except the keyboard's key code range).
pub mod descriptors {
    /// Boot keyboard with 5 LED outputs. Key codes go up to 0xFF (F13-F24,
    /// media and international keys); boot-protocol hosts ignore the descriptor.
    #[rustfmt::skip]
    pub const BOOT_KEYBOARD: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01,
        0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
        0x95, 0x01, 0x75, 0x08, 0x81, 0x03,
        0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02,
        0x95, 0x01, 0x75, 0x03, 0x91, 0x03,
        0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x05, 0x07, 0x19, 0x00, 0x29, 0xFF, 0x81, 0x00,
        0xC0,
    ];

    /// Boot mouse: 8 buttons, relative X, Y, wheel.
    #[rustfmt::skip]
    pub const BOOT_MOUSE: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01,
        0x09, 0x01, 0xA1, 0x00,
        0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x95, 0x08, 0x75, 0x01, 0x81, 0x02,
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06,
        0xC0,
        0xC0,
    ];

    /// Absolute mouse (report id at byte 1): 3 buttons,
    /// absolute X and Y in 0..=32767.
    #[rustfmt::skip]
    pub const ABSOLUTE_MOUSE: &[u8] = &[
        0x85, 0x01,
        0x09, 0x01, 0xA1, 0x00,
        0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x81, 0x02,
        0x95, 0x01, 0x75, 0x05, 0x81, 0x03,
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31,
        0x16, 0x00, 0x00, 0x26, 0xFF, 0x7F, 0x36, 0x00, 0x00, 0x46, 0xFF, 0x7F,
        0x75, 0x10, 0x95, 0x02, 0x81, 0x02,
        0xC0,
    ];

    /// Wheel (report id at byte 1): relative wheel.
    #[rustfmt::skip]
    pub const WHEEL: &[u8] = &[
        0x85, 0x01,
        0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x35, 0x00, 0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06,
    ];
}

/// Keyboard LED output report, 1 byte (bit 0 Num Lock, 1 Caps Lock,
/// 2 Scroll Lock, 3 Compose, 4 Kana).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LedsReport(pub u8);

/// Non-boot reports that can be composed into one descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReportKind {
    AbsoluteMouse,
    Wheel,
}

impl ReportKind {
    pub fn descriptor(self) -> &'static [u8] {
        match self {
            Self::AbsoluteMouse => descriptors::ABSOLUTE_MOUSE,
            Self::Wheel => descriptors::WHEEL,
        }
    }

    pub fn report_len(self) -> usize {
        match self {
            // Report id, buttons, X and Y little-endian.
            Self::AbsoluteMouse => 6,
            // Report id, wheel.
            Self::Wheel => 2,
        }
    }
}

/// A composed report descriptor (`HidDescriptor`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HidDescriptor {
    pub bytes: Vec<u8>,
    pub reports: Vec<ReportKind>,
    /// Longest report, written to the function's `report_length`.
    pub max_report_len: usize,
}

impl HidDescriptor {
    /// Report ids are 1-based in the order the reports were added.
    pub fn report_id(&self, kind: ReportKind) -> Option<u8> {
        self.reports.iter().position(|&k| k == kind).map(|i| i as u8 + 1)
    }
}

/// `HidDescriptorBuilder`.
#[derive(Clone, Debug, Default)]
pub struct HidDescriptorBuilder {
    bytes: Vec<u8>,
    reports: Vec<ReportKind>,
    max_report_len: usize,
}

impl HidDescriptorBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Usage Page (Generic Desktop), Usage (Mouse), Collection (Application).
    pub fn begin_mouse_collection(mut self) -> Self {
        self.bytes.extend_from_slice(&[0x05, 0x01, 0x09, 0x02, 0xa1, 0x01]);
        self
    }

    /// Appends a report's descriptor with the next report id written at byte 1.
    pub fn add_report(mut self, kind: ReportKind) -> Self {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(kind.descriptor());
        self.reports.push(kind);
        self.bytes[start + 1] = self.reports.len() as u8;
        self.max_report_len = self.max_report_len.max(kind.report_len());
        self
    }

    pub fn end_collection(mut self) -> Self {
        self.bytes.push(0xc0);
        self
    }

    pub fn build(self) -> HidDescriptor {
        HidDescriptor { bytes: self.bytes, reports: self.reports, max_report_len: self.max_report_len }
    }
}

/// The composite mouse: absolute pointer (report 1) and wheel (report 2) in one mouse collection.
pub fn composite_mouse_descriptor() -> HidDescriptor {
    HidDescriptorBuilder::new().begin_mouse_collection().add_report(ReportKind::AbsoluteMouse).add_report(ReportKind::Wheel).end_collection().build()
}

#[cfg(unix)]
mod dev {
    use super::LedsReport;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::path::Path;

    /// A report the host has not taken after this long (a suspended host takes none) fails
    /// with `TimedOut` instead of blocking every later report.
    const WRITE_TIMEOUT_MS: i32 = 1000;

    /// Opens a `/dev/hidgN` node for writing reports (non-blocking; `write_report` waits).
    pub fn open_writer(path: &Path) -> io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path)
    }

    /// Writes one report in a single `write` (f_hid sends one report per write and takes
    /// the next one once the host read the previous; `ESHUTDOWN` means the function is not
    /// bound or the host disconnected).
    pub fn write_report(file: &mut File, report: &[u8]) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(WRITE_TIMEOUT_MS as u64);
        loop {
            match file.write(report) {
                Ok(n) if n == report.len() => return Ok(()),
                Ok(_) => return Err(io::Error::new(io::ErrorKind::WriteZero, "short HID report write")),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as i32;
                    if left == 0 {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the host took no HID report for 1 s"));
                    }
                    let mut pfd = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                    // SAFETY: one valid pollfd for the duration of the call.
                    let ready = unsafe { libc::poll(&mut pfd, 1, left) };
                    if ready < 0 {
                        let e = io::Error::last_os_error();
                        if e.kind() != io::ErrorKind::Interrupted {
                            return Err(e);
                        }
                    } else if ready == 0 {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the host took no HID report for 1 s"));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Blocks until the host sends a keyboard LED output report on `path`
    /// (the boot keyboard's `/dev/hidgN`). `Ok(None)` on a short read.
    pub fn read_leds(path: &Path) -> io::Result<Option<LedsReport>> {
        let mut b = [0u8; 1];
        Ok((File::open(path)?.read(&mut b)? == 1).then_some(LedsReport(b[0])))
    }
}

#[cfg(unix)]
pub use dev::{open_writer, read_leds, write_report};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_lengths() {
        assert_eq!(descriptors::BOOT_KEYBOARD.len(), 64);
        assert_eq!(descriptors::BOOT_MOUSE.len(), 46);
        assert_eq!(descriptors::ABSOLUTE_MOUSE.len(), 53);
        assert_eq!(descriptors::WHEEL.len(), 18);
    }

    #[test]
    fn composite_mouse_matches_reference_bytes() {
        // Reference bytes: composite mouse (absolute pointer and
        // wheel reports in one mouse collection).
        const REFERENCE: &str = "05010902a10185010901a1000509190129031500250175019503810295017505810305010930\
                              093116000026ff7f36000046ff7f751095028102c0850209381581257f35004500750895018106c0";
        let d = composite_mouse_descriptor();
        let hex: String = d.bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, REFERENCE.replace(' ', ""));
        assert_eq!(d.bytes.len(), 78);
        assert_eq!(d.max_report_len, 6);
        assert_eq!(d.report_id(ReportKind::AbsoluteMouse), Some(1));
        assert_eq!(d.report_id(ReportKind::Wheel), Some(2));
    }
}
