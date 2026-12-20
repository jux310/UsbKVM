//! UDC names, state and soft connect.
//! Binding a gadget to a UDC is done through its `UDC` attribute
//! ([`crate::configfs::Gadget::bind`]).

use std::io;
use std::path::Path;

pub const UDC_CLASS_PATH: &str = "/sys/class/udc";

/// `/sys/class/udc/<udc>/state` (`usb_state_string` in the kernel).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    Unknown,
    NotAttached,
    Attached,
    Powered,
    Reconnecting,
    Unauthenticated,
    Default,
    Address,
    Configured,
    Suspended,
}

impl State {
    pub fn parse(s: &str) -> Self {
        match s.trim_end_matches('\n') {
            "not attached" => Self::NotAttached,
            "attached" => Self::Attached,
            "powered" => Self::Powered,
            "reconnecting" => Self::Reconnecting,
            "unauthenticated" => Self::Unauthenticated,
            "default" => Self::Default,
            "address" => Self::Address,
            "configured" => Self::Configured,
            "suspended" => Self::Suspended,
            _ => Self::Unknown,
        }
    }

    /// `IsAttachedState`: attached or configured.
    pub fn is_attached(self) -> bool {
        matches!(self, Self::Attached | Self::Configured)
    }
}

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

pub fn state(udc: &str) -> io::Result<State> {
    Ok(State::parse(&std::fs::read_to_string(Path::new(UDC_CLASS_PATH).join(udc).join("state"))?))
}

/// Writes `connect` or `disconnect` to `soft_connect` (pull-up on or off).
pub fn soft_connect(udc: &str, connect: bool) -> io::Result<()> {
    std::fs::write(Path::new(UDC_CLASS_PATH).join(udc).join("soft_connect"), if connect { "connect\n" } else { "disconnect\n" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_states() {
        assert_eq!(State::parse("configured\n"), State::Configured);
        assert_eq!(State::parse("not attached\n"), State::NotAttached);
        assert_eq!(State::parse("suspended"), State::Suspended);
        assert_eq!(State::parse("weird\n"), State::Unknown);
        assert!(State::Configured.is_attached() && State::Attached.is_attached());
        assert!(!State::Suspended.is_attached() && !State::Powered.is_attached());
    }
}
