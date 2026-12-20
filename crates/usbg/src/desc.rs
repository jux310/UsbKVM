//! FunctionFS wire formats: USB descriptors, the descriptors and strings blobs
//! written to ep0, control requests and ep0 events. Pure, testable anywhere.
//!
//! Byte layouts are packed little-endian structs following
//! `include/uapi/linux/usb/functionfs.h`.

use std::fmt;

/// `FUNCTIONFS_DESCRIPTORS_MAGIC_V2`.
pub const DESCRIPTORS_MAGIC_V2: u32 = 3;
/// `FUNCTIONFS_STRINGS_MAGIC`.
pub const STRINGS_MAGIC: u32 = 2;

/// Flags of the descriptors head (`enum functionfs_flags`).
pub mod flags {
    pub const HAS_FS_DESC: u32 = 1;
    pub const HAS_HS_DESC: u32 = 2;
    pub const HAS_SS_DESC: u32 = 4;
    pub const HAS_MS_OS_DESC: u32 = 8;
    pub const VIRTUAL_ADDR: u32 = 16;
    pub const EVENTFD: u32 = 32;
    /// Deliver control requests for every recipient, not only this interface.
    pub const ALL_CTRL_RECIP: u32 = 64;
    /// Deliver control requests while the device is unconfigured (config 0).
    pub const CONFIG0_SETUP: u32 = 128;
}

pub const DT_INTERFACE: u8 = 0x04;
pub const DT_ENDPOINT: u8 = 0x05;

/// One raw USB descriptor: 2 to 255 bytes, `bLength` equal to its size.
#[derive(Clone, PartialEq, Eq)]
pub struct Descriptor(Vec<u8>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDescriptor;

impl fmt::Display for InvalidDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("descriptor must be 2..=255 bytes with bLength equal to its size")
    }
}

impl std::error::Error for InvalidDescriptor {}

impl Descriptor {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, InvalidDescriptor> {
        if bytes.len() < 2 || bytes.len() > 255 || bytes[0] as usize != bytes.len() {
            return Err(InvalidDescriptor);
        }
        Ok(Self(bytes.to_vec()))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Descriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Descriptor({:02x?})", self.0)
    }
}

/// `struct usb_interface_descriptor` (9 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterfaceDescriptor {
    pub interface_number: u8,
    pub alternate_setting: u8,
    pub num_endpoints: u8,
    pub interface_class: u8,
    pub interface_subclass: u8,
    pub interface_protocol: u8,
    pub interface_string_index: u8,
}

impl InterfaceDescriptor {
    pub const LEN: u8 = 9;

    pub fn to_bytes(&self) -> [u8; 9] {
        [
            Self::LEN,
            DT_INTERFACE,
            self.interface_number,
            self.alternate_setting,
            self.num_endpoints,
            self.interface_class,
            self.interface_subclass,
            self.interface_protocol,
            self.interface_string_index,
        ]
    }
}

impl From<InterfaceDescriptor> for Descriptor {
    fn from(d: InterfaceDescriptor) -> Self {
        Descriptor(d.to_bytes().to_vec())
    }
}

/// `struct usb_endpoint_descriptor` without the audio fields (7 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EndpointDescriptor {
    /// Endpoint number, with bit 7 set for IN.
    pub endpoint_address: u8,
    /// Transfer type: 0 control, 1 isochronous, 2 bulk, 3 interrupt.
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
}

impl EndpointDescriptor {
    pub const LEN: u8 = 7;

    pub fn to_bytes(&self) -> [u8; 7] {
        let mps = self.max_packet_size.to_le_bytes();
        [Self::LEN, DT_ENDPOINT, self.endpoint_address, self.attributes, mps[0], mps[1], self.interval]
    }
}

impl From<EndpointDescriptor> for Descriptor {
    fn from(d: EndpointDescriptor) -> Self {
        Descriptor(d.to_bytes().to_vec())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoDescriptors;

impl fmt::Display for NoDescriptors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no descriptors were provided")
    }
}

impl std::error::Error for NoDescriptors {}

/// The v2 descriptors blob written first to ep0 :
/// head (magic, length, flags), one count per present speed, then the
/// descriptors of each speed. `extra_flags` are OR-ed with the speed flags.
pub fn descriptors_blob(fs: &[Descriptor], hs: &[Descriptor], ss: &[Descriptor], extra_flags: u32) -> Result<Vec<u8>, NoDescriptors> {
    if fs.is_empty() && hs.is_empty() && ss.is_empty() {
        return Err(NoDescriptors);
    }
    let speeds = [(fs, flags::HAS_FS_DESC), (hs, flags::HAS_HS_DESC), (ss, flags::HAS_SS_DESC)];
    let mut flags_v = extra_flags;
    let mut length = 12u32;
    for (descs, flag) in speeds {
        if !descs.is_empty() {
            flags_v |= flag;
            length += 4 + descs.iter().map(|d| d.0.len() as u32).sum::<u32>();
        }
    }
    let mut out = Vec::with_capacity(length as usize);
    out.extend_from_slice(&DESCRIPTORS_MAGIC_V2.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&flags_v.to_le_bytes());
    for (descs, _) in speeds {
        if !descs.is_empty() {
            out.extend_from_slice(&(descs.len() as u32).to_le_bytes());
        }
    }
    for (descs, _) in speeds {
        for d in descs {
            out.extend_from_slice(&d.0);
        }
    }
    debug_assert_eq!(out.len(), length as usize);
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidStrings {
    Empty,
    /// A string contains a NUL byte.
    Nul,
}

impl fmt::Display for InvalidStrings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("no strings were provided"),
            Self::Nul => f.write_str("string contains a NUL byte"),
        }
    }
}

impl std::error::Error for InvalidStrings {}

/// The strings blob written second to ep0 : head
/// (magic, length, str_count, lang_count = 1), the language code, then each
/// string as UTF-8 with a terminating NUL. String index 1 is `strings[0]`.
pub fn strings_blob(lang: u16, strings: &[&str]) -> Result<Vec<u8>, InvalidStrings> {
    if strings.is_empty() {
        return Err(InvalidStrings::Empty);
    }
    if strings.iter().any(|s| s.as_bytes().contains(&0)) {
        return Err(InvalidStrings::Nul);
    }
    let length = 16 + 2 + strings.iter().map(|s| s.len() as u32 + 1).sum::<u32>();
    let mut out = Vec::with_capacity(length as usize);
    out.extend_from_slice(&STRINGS_MAGIC.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&lang.to_le_bytes());
    for s in strings {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    }
    Ok(out)
}

/// `struct usb_ctrlrequest` (8 bytes, little-endian).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ControlRequest {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl ControlRequest {
    pub fn from_bytes(b: &[u8; 8]) -> Self {
        Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    pub fn to_bytes(&self) -> [u8; 8] {
        let v = self.value.to_le_bytes();
        let i = self.index.to_le_bytes();
        let l = self.length.to_le_bytes();
        [self.request_type, self.request, v[0], v[1], i[0], i[1], l[0], l[1]]
    }

    /// Device to host (the data stage, if any, is written by the device).
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
    pub fn is_device_recipient(&self) -> bool {
        self.request_type & 0x1f == 0
    }
    pub fn is_interface_recipient(&self) -> bool {
        self.request_type & 0x1f == 1
    }
    pub fn is_standard(&self) -> bool {
        self.request_type & 0x60 == 0
    }
    pub fn is_class(&self) -> bool {
        self.request_type & 0x60 == 0x20
    }
    pub fn is_vendor(&self) -> bool {
        self.request_type & 0x60 == 0x40
    }
    /// `bRequest == GET_DESCRIPTOR` (any request type).
    pub fn is_get_descriptor(&self) -> bool {
        self.request == 0x06
    }
}

/// Size of `struct usb_functionfs_event`: setup (8), type (1), padding (3).
pub const EVENT_SIZE: usize = 12;

/// An event read from ep0 (`enum usb_functionfs_event_type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Bind,
    Unbind,
    Enable,
    Disable,
    Setup(ControlRequest),
    Suspend,
    Resume,
    Unknown(u8),
}

impl Event {
    pub fn from_bytes(b: &[u8; EVENT_SIZE]) -> Self {
        match b[8] {
            0 => Self::Bind,
            1 => Self::Unbind,
            2 => Self::Enable,
            3 => Self::Disable,
            4 => Self::Setup(ControlRequest::from_bytes(b[..8].try_into().unwrap())),
            5 => Self::Suspend,
            6 => Self::Resume,
            t => Self::Unknown(t),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl_descs(vendor: Option<&[u8]>) -> Vec<Descriptor> {
        let mut v = vec![Descriptor::from(InterfaceDescriptor { num_endpoints: 1, interface_class: 0xff, interface_string_index: 1, ..Default::default() })];
        if let Some(vd) = vendor {
            v.push(Descriptor::from_bytes(vd).unwrap());
        }
        v.push(EndpointDescriptor { endpoint_address: 1, attributes: 0x02, max_packet_size: 512, interval: 0 }.into());
        v
    }

    /// The fallback blob written when the vendor descriptor is rejected
    /// (reference bytes): interface + bulk OUT ep1, same list for FS and HS, flags
    /// Config0Setup | AllCtrlRecip | FS | HS.
    #[test]
    fn dl_fallback_descriptors_blob() {
        let d = dl_descs(None);
        let blob = descriptors_blob(&d, &d, &[], flags::CONFIG0_SETUP | flags::ALL_CTRL_RECIP).unwrap();
        #[rustfmt::skip]
        let expected: &[u8] = &[
            3, 0, 0, 0,          // magic v2
            52, 0, 0, 0,         // length: 12 + 2 * (4 + 9 + 7)
            0xc3, 0, 0, 0,       // flags
            2, 0, 0, 0,          // fs count
            2, 0, 0, 0,          // hs count
            9, 4, 0, 0, 1, 0xff, 0, 0, 1,
            7, 5, 1, 2, 0x00, 0x02, 0,
            9, 4, 0, 0, 1, 0xff, 0, 0, 1,
            7, 5, 1, 2, 0x00, 0x02, 0,
        ];
        assert_eq!(blob, expected);
    }

    #[test]
    fn dl_descriptors_with_vendor_descriptor() {
        let vendor = [5u8, 0x5f, 1, 0, 3];
        let d = dl_descs(Some(&vendor));
        let blob = descriptors_blob(&d, &d, &[], flags::CONFIG0_SETUP | flags::ALL_CTRL_RECIP).unwrap();
        assert_eq!(&blob[4..8], &(12u32 + 2 * (4 + 9 + 5 + 7)).to_le_bytes());
        assert_eq!(&blob[12..20], &[3, 0, 0, 0, 3, 0, 0, 0]);
        assert_eq!(&blob[20 + 9..20 + 14], &vendor);
        assert_eq!(blob.len(), 12 + 2 * (4 + 9 + 5 + 7));
    }

    #[test]
    fn speed_flags_and_counts_only_for_present_speeds() {
        let d = dl_descs(None);
        let blob = descriptors_blob(&[], &d, &d, 0).unwrap();
        assert_eq!(&blob[8..12], &6u32.to_le_bytes());
        assert_eq!(&blob[12..20], &[2, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(descriptors_blob(&[], &[], &[], 0), Err(NoDescriptors));
    }

    #[test]
    fn strings_blob_bytes() {
        let blob = strings_blob(0x409, &["UsbKVM", "UsbKVM", "123456"]).unwrap();
        let mut expected = vec![2, 0, 0, 0, 39, 0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0, 0x09, 0x04];
        expected.extend_from_slice(b"UsbKVM\x00UsbKVM\x00123456\x00");
        assert_eq!(expected.len(), 39);
        assert_eq!(blob, expected);
        assert_eq!(strings_blob(0x409, &[]), Err(InvalidStrings::Empty));
        assert_eq!(strings_blob(0x409, &["a\0b"]), Err(InvalidStrings::Nul));
    }

    #[test]
    fn descriptor_validation() {
        assert!(Descriptor::from_bytes(&[2, 0x5f]).is_ok());
        assert!(Descriptor::from_bytes(&[1]).is_err());
        assert!(Descriptor::from_bytes(&[3, 0x5f]).is_err());
    }

    #[test]
    fn control_request_and_events() {
        let raw = [0xc0, 0x02, 0x00, 0x80, 0xa1, 0x00, 0x02, 0x00];
        let r = ControlRequest::from_bytes(&raw);
        assert_eq!(r, ControlRequest { request_type: 0xc0, request: 2, value: 0x8000, index: 0xa1, length: 2 });
        assert!(r.is_in() && r.is_vendor() && r.is_device_recipient());
        assert!(!r.is_standard() && !r.is_class() && !r.is_interface_recipient());
        assert_eq!(r.to_bytes(), raw);

        let mut ev = [0u8; EVENT_SIZE];
        ev[..8].copy_from_slice(&raw);
        ev[8] = 4;
        assert_eq!(Event::from_bytes(&ev), Event::Setup(r));
        for (t, e) in
            [(0, Event::Bind), (1, Event::Unbind), (2, Event::Enable), (3, Event::Disable), (5, Event::Suspend), (6, Event::Resume), (9, Event::Unknown(9))]
        {
            ev[8] = t;
            assert_eq!(Event::from_bytes(&ev), e);
        }
    }
}
