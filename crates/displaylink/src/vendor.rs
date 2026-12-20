//! The DisplayLink vendor descriptor and the pure parts of the vendor
//! control requests.

/// Length of [`VendorDescriptor::bytes`].
pub const VENDOR_DESCRIPTOR_LEN: usize = 26;

/// Descriptor type of the vendor descriptor (also `GET_DESCRIPTOR` 0x5f00).
pub const VENDOR_DESCRIPTOR_TYPE: u8 = 0x5f;

const KEY_MAX_AREA: u16 = 0x0200;
const KEY_MAX_WIDTH: u16 = 0x0201;
const KEY_MAX_HEIGHT: u16 = 0x0202;

/// The 0x5f descriptor: version 1 and the maximum area, width and height as
/// (key, length 4, u32) records, all little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VendorDescriptor {
    pub max_width: u16,
    pub max_height: u16,
    pub max_pixels: u32,
}

impl VendorDescriptor {
    pub fn bytes(&self) -> [u8; VENDOR_DESCRIPTOR_LEN] {
        let mut b = [0u8; VENDOR_DESCRIPTOR_LEN];
        b[0] = VENDOR_DESCRIPTOR_LEN as u8;
        b[1] = VENDOR_DESCRIPTOR_TYPE;
        b[2..4].copy_from_slice(&1u16.to_le_bytes());
        b[4] = VENDOR_DESCRIPTOR_LEN as u8 - 2;
        let records = [(KEY_MAX_AREA, self.max_pixels), (KEY_MAX_WIDTH, self.max_width as u32), (KEY_MAX_HEIGHT, self.max_height as u32)];
        for (i, (key, value)) in records.into_iter().enumerate() {
            let o = 5 + i * 7;
            b[o..o + 2].copy_from_slice(&key.to_le_bytes());
            b[o + 2] = 4;
            b[o + 3..o + 7].copy_from_slice(&value.to_le_bytes());
        }
        b
    }

    /// The checksum the host verifies with request 0x05 (over the bytes after
    /// length and type), sent as a little-endian i32.
    pub fn checksum(&self) -> i32 {
        let mut c: i32 = 0;
        for &value in &self.bytes()[2..] {
            let v = value as i32;
            c ^= -((v ^ c) & 1) & 0x101e;
            c = (-(((v >> 1) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1);
            c = (-(((v >> 2) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1);
            c = (-(((v >> 3) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1);
            c = (-(((v >> 4) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1);
            c = (-(((v >> 5) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1);
            c = (-(((v >> 6) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1);
            c = ((-(((v >> 7) ^ (c >> 1)) & 1) & 0x101e) ^ (c >> 1)) >> 1;
        }
        c
    }
}

/// Device flags of request 0x06: ASIC chip, standalone boot, 0x5000 (unknown
/// flags the real devices report) and bit 0 when the vendor descriptor could
/// be registered with FunctionFS ("reconfigure").
pub fn device_flags(vendor_descriptor_supported: bool) -> u32 {
    const CHIP_ASIC: u32 = 0b11 << 30;
    const BOOT_STANDALONE: u32 = 0b11 << 28;
    const RECONFIGURE: u32 = 1;
    const UNKNOWN: u32 = 0x5 << 12;
    CHIP_ASIC | BOOT_STANDALONE | if vendor_descriptor_supported { RECONFIGURE } else { 0 } | UNKNOWN
}

/// The two encryption keys Windows' driver sets with request 0x12 (null
/// keys; anything else is worth a log line, the device does not encrypt).
pub const KNOWN_ENCRYPTION_KEYS: [[u8; 16]; 2] = [
    [0x57, 0xcd, 0xdc, 0xa7, 0x1c, 0x88, 0x5e, 0x15, 0x60, 0xfe, 0xc6, 0x97, 0x16, 0x3d, 0x47, 0xf2],
    [0x47, 0x3d, 0x16, 0x97, 0xc6, 0xfe, 0x60, 0x15, 0x5e, 0x88, 0x1c, 0xa7, 0xdc, 0xb7, 0x6f, 0xf2],
];

/// A USB SETUP packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlRequest {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl ControlRequest {
    pub fn is_direction_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    pub fn is_device_recipient(&self) -> bool {
        self.request_type & 0x1f == 0
    }

    pub fn is_vendor(&self) -> bool {
        self.request_type & 0x60 == 0x40
    }

    pub fn is_get_descriptor(&self) -> bool {
        self.request == 0x06
    }

    /// Whether [`crate::Device::control`] handles this OUT request, so the
    /// caller must read its `length` data bytes from ep0 first and pass them.
    pub fn wants_out_data(&self) -> bool {
        !self.is_direction_in() && self.is_device_recipient() && self.is_vendor() && matches!(self.request, 0x03 | 0x12 | 0x14)
    }
}

/// Answer to a control request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlReply {
    /// IN request: send these bytes (exactly `length` of them, or fewer for
    /// the descriptor).
    In(Vec<u8>),
    /// OUT request handled; its data was consumed.
    Out,
    /// Not a DisplayLink request: do what the FunctionFS default does (a
    /// zero-length IN reply, or a zero-length OUT read).
    Unhandled,
}

/// Answer to EDID read 0x02: status byte (0 ok, 1 out of range, then all
/// zeros) followed by `length - 1` EDID bytes from `offset`.
pub fn edid_response(edid: &[u8], offset: u32, length: u16) -> Vec<u8> {
    let mut out = vec![0u8; length as usize];
    if length == 0 {
        // No room even for the status byte; nothing to send.
        return out;
    }
    let n = length as u32 - 1;
    let len = edid.len() as u32;
    if offset > len || n > len || offset + n > len {
        out[0] = 1;
    } else {
        out[1..].copy_from_slice(&edid[offset as usize..(offset + n) as usize]);
    }
    out
}
