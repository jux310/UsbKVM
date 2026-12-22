//! UDC names, state and soft connect.
//! Binding a gadget to a UDC is done through its `UDC` attribute
//! ([`crate::configfs::Gadget::bind`]).

use std::io;
use std::path::Path;

pub const UDC_CLASS_PATH: &str = "/sys/class/udc";

/// Names of the UDCs (`3f980000.usb` on the Pi Zero 2 W).
pub fn names() -> io::Result<Vec<String>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(UDC_CLASS_PATH)? {
        if let Some(n) = e?.file_name().to_str() {
            v.push(n.to_owned());
        }
    }
    v.sort();
    Ok(v)
}

/// `/sys/class/udc/<udc>/state` (`usb_state_string` in the kernel): `configured`,
/// `not attached`...
pub fn state(udc: &str) -> io::Result<String> {
    Ok(std::fs::read_to_string(Path::new(UDC_CLASS_PATH).join(udc).join("state"))?.trim_end_matches('\n').to_owned())
}

/// Writes `connect` or `disconnect` to `soft_connect` (pull-up on or off).
pub fn soft_connect(udc: &str, connect: bool) -> io::Result<()> {
    std::fs::write(Path::new(UDC_CLASS_PATH).join(udc).join("soft_connect"), if connect { "connect\n" } else { "disconnect\n" })
}
