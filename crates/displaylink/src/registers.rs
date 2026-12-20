//! Register addresses. Registers live in device RAM
//! at [`REGISTER_RAM_OFFSET`], one byte each, multi-byte values big-endian.

/// Offset of the 256 register bytes in the 64 KiB device RAM.
pub const REGISTER_RAM_OFFSET: usize = 0xc300;

pub const COLOR_DEPTH: u8 = 0x00;
pub const H_PIXELS: u8 = 0x0f;
pub const V_PIXELS: u8 = 0x17;
pub const BASE_OFFSET16: u8 = 0x20;
pub const LINE_STRIDE16: u8 = 0x23;
pub const BASE_OFFSET8: u8 = 0x26;
pub const LINE_STRIDE8: u8 = 0x29;
/// Writing a non-zero value applies the registers (the frame sync); while it
/// holds a non-zero value every register write applies them at once, while it
/// is 0 (locked) writes are only stored.
pub const REGISTERS_UPDATE: u8 = 0xff;
