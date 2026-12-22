//! The device: RAM with the registers, the framebuffer, the decompression
//! tables, the dirty map and the command loop.

use crate::commands::{self, DecodeError, *};
use crate::dirty::DirtyMap;
use crate::edid::{EDID_LEN, Edid};
use crate::registers::*;
use crate::vendor::{self, ControlReply, ControlRequest, VendorDescriptor};
use dldecode::Tables;
use dldecode::par::TableSlot;
use std::sync::Arc;

/// Size of the device RAM (vendor requests 0x03/0x04; registers at
/// [`REGISTER_RAM_OFFSET`]).
pub const RAM_LEN: usize = 64 * 1024;

/// The 16 MiB address space plus slack: commands may run up to 1022 bytes
/// past an address, and dldecode's Comp16 touches 16 more bytes past a command.
pub const FB_LEN: usize = 16 * 1024 * 1024 + 4096;

/// First bytes of [`Device::save_state`] (bump the number when the layout changes).
const STATE_MAGIC: &[u8; 8] = b"UKDLst02";

/// What every framebuffer pixel starts as (RGB565 green).
pub const INITIAL_PIXEL: u16 = 0b0000_0111_1110_0000;

/// Geometry the host applied with the registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Byte address of the RGB565 plane.
    pub base16: u32,
    /// Bytes per line of the RGB565 plane (2 * width when the register is 0).
    pub stride16: u32,
    pub base8: u32,
    pub stride8: u32,
}

/// The RGB565 plane on screen.
#[derive(Clone, Copy, Debug)]
pub struct Frame16<'a> {
    /// Horizontal resolution from the registers.
    pub width: u32,
    pub height: u32,
    /// Pixels per line (`stride16 / 2`): at least `width` when the host pads
    /// its lines.
    pub stride: u32,
    /// Byte address of the plane in device memory.
    pub base: usize,
    /// `stride * height` little-endian RGB565 pixels.
    pub bytes: &'a [u8],
}

impl<'a> Frame16<'a> {
    /// The pixels as `u16`, or `None` if the host put the plane at an odd
    /// address (then use [`Frame16::bytes`]).
    pub fn pixels(&self) -> Option<&'a [u16]> {
        bytemuck::try_cast_slice(self.bytes).ok()
    }
}

/// What happened since the last [`Device::take_events`] (coalesced, so it
/// never grows).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Events {
    /// Register 0xff writes with a non-zero value (frame syncs).
    pub frame_syncs: u64,
    /// The applied geometry ([`Mode`]) changed.
    pub mode_changed: bool,
    /// A LoadDecompTable command was applied.
    pub tables_loaded: bool,
    /// A LoadDecompTable header was not the known `26 38 71 cd` (logged;
    /// decoding goes on).
    pub unknown_table_header: bool,
    /// Commands that failed to decode (the rest of their transfer was dropped).
    pub errors: u64,
    pub last_error: Option<DecodeError>,
}

/// Result of [`Device::process_until_sync`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Bytes processed.
    pub consumed: usize,
    /// Stopped right after a register write that applied the registers with
    /// 0xff non-zero (a frame sync); the rest of the stream is unprocessed.
    pub sync: bool,
}

/// The DisplayLink device model. Pure logic, no I/O and no threads; see
/// [`crate::SharedDevice`] and the decoders for running it.
pub struct Device {
    ram: Box<[u8]>,
    /// Stored as `u16` so the RGB565 plane can be borrowed as pixels.
    fb: Box<[u16]>,
    mode: Mode,
    tables: Option<Arc<Tables>>,
    /// The LoadDecompTable command the tables came from (for [`Device::save_state`]).
    table_command: Option<Box<[u8]>>,
    table_slot: Option<Arc<TableSlot>>,
    dirty: DirtyMap,
    events: Events,
    /// Commands that failed to decode since the device was created (never reset).
    decode_errors: u64,
    edid: [u8; EDID_LEN],
    vendor_descriptor: VendorDescriptor,
    vendor_descriptor_supported: bool,
}

impl Device {
    /// A device presenting `edid` and accepting modes up to the given size
    /// (the vendor descriptor). The framebuffer starts green, the dirty map
    /// with "everything changed".
    pub fn new(edid: &Edid, max_width: u16, max_height: u16, max_pixels: u32) -> Self {
        assert!(max_width > 0 && max_width <= i16::MAX as u16 && max_height > 0 && max_height <= i16::MAX as u16);
        Device {
            ram: vec![0; RAM_LEN].into_boxed_slice(),
            fb: vec![INITIAL_PIXEL; FB_LEN / 2].into_boxed_slice(),
            mode: Mode::default(),
            tables: None,
            table_command: None,
            table_slot: None,
            dirty: DirtyMap::new(FB_LEN),
            events: Events::default(),
            decode_errors: 0,
            edid: edid.bytes(),
            vendor_descriptor: VendorDescriptor { max_width, max_height, max_pixels },
            vendor_descriptor_supported: false,
        }
    }

    // ----- Commands -----

    /// Processes a command stream (one USB transfer, with any bytes carried
    /// from the previous one in front).
    /// Returns the bytes processed: up to the first incomplete command (0 if
    /// it is the first one; the caller puts the rest in front of the next
    /// transfer), or the whole stream after an unknown or invalid command (the rest is
    /// dropped and recorded in [`Events::errors`]).
    pub fn process(&mut self, stream: &[u8]) -> usize {
        self.run(stream, false).consumed
    }

    /// Like [`Device::process`], but stops right after a frame sync so the
    /// caller can let the publisher read the frame at that point. Calling it again on
    /// the rest of the stream until `sync` is false gives the same state and
    /// the same total as one [`Device::process`].
    pub fn process_until_sync(&mut self, stream: &[u8]) -> Step {
        self.run(stream, true)
    }

    fn run(&mut self, s: &[u8], stop_at_sync: bool) -> Step {
        let end = s.len();
        let mut p = 0;
        while end - p >= 2 {
            let header = u16::from_le_bytes([s[p], s[p + 1]]);
            let cs = p + 2;
            let rest = &s[cs..];
            let fb: &mut [u8] = bytemuck::cast_slice_mut(&mut self.fb);
            let used = match header {
                COMP16 => match &self.tables {
                    Some(t) => comp16(t, rest, fb),
                    None => return self.fail(DecodeError::NoTables { offset: p }, end),
                },
                COMP8 => match &self.tables {
                    Some(t) => dldecode::comp8_skip(t, rest),
                    None => return self.fail(DecodeError::NoTables { offset: p }, end),
                },
                RLX16 => rlx16(fb, rest),
                RLX8 => rlx8(fb, rest),
                FLUSH | TRAILING_DOUBLE_ZERO => {
                    p += 2;
                    continue;
                }
                NOOP | TRAILING_ZERO => {
                    p += 1;
                    continue;
                }
                SET_REGISTER => {
                    let (used, sync) = self.set_registers(rest, stop_at_sync);
                    if sync {
                        return Step { consumed: cs + used, sync: true };
                    }
                    used
                }
                WRITE8 => write8(fb, rest),
                WRITE16 => write16(fb, rest),
                FILL8 => fill8(fb, rest),
                FILL16 => fill16(fb, rest),
                COPY8 => copy(fb, rest, 1),
                COPY16 => copy(fb, rest, 2),
                LOAD_TABLE => match self.load_table(rest) {
                    Ok(used) => used,
                    Err(()) => return self.fail(DecodeError::BadTable { offset: p }, end),
                },
                _ => return self.fail(DecodeError::UnknownCommand { header, offset: p }, end),
            };
            // Also when the command is incomplete: it may have written part of it.
            self.mark_written(header, rest);
            if used == 0 {
                return Step { consumed: p, sync: false };
            }
            p = cs + used;
        }
        Step { consumed: p, sync: false }
    }

    #[cold]
    fn fail(&mut self, e: DecodeError, end: usize) -> Step {
        self.events.errors += 1;
        self.decode_errors += 1;
        self.events.last_error = Some(e);
        Step { consumed: end, sync: false }
    }

    /// `address: u8, value: u8`, then as many further SetRegister commands
    /// as follow in whole dwords. With `stop_at_sync`, returns right after a
    /// write that applied the registers with 0xff non-zero.
    fn set_registers(&mut self, s: &[u8], stop_at_sync: bool) -> (usize, bool) {
        if s.len() < 2 {
            return (0, false);
        }
        if self.set_register(s[0], s[1]) && stop_at_sync {
            return (2, true);
        }
        let mut p = 2;
        while s.len() - p >= 4 {
            if u16::from_le_bytes([s[p], s[p + 1]]) != SET_REGISTER {
                break;
            }
            let sync = self.set_register(s[p + 2], s[p + 3]);
            p += 4;
            if sync && stop_at_sync {
                return (p, true);
            }
        }
        (p, false)
    }

    /// Writes a register. Register 0xff: stores the value and, if it is
    /// non-zero, applies the registers (a frame sync, returns true). Other
    /// registers: stores the value and applies them if 0xff is non-zero.
    pub fn set_register(&mut self, address: u8, value: u8) -> bool {
        let r = REGISTER_RAM_OFFSET;
        self.ram[r + address as usize] = value;
        if address == REGISTERS_UPDATE {
            if value != 0 {
                self.apply_registers();
                self.events.frame_syncs += 1;
                return true;
            }
        } else if self.ram[r + REGISTERS_UPDATE as usize] != 0 {
            self.apply_registers();
        }
        false
    }

    fn apply_registers(&mut self) {
        let r = &self.ram[REGISTER_RAM_OFFSET..REGISTER_RAM_OFFSET + 256];
        let u16be = |a: u8| u16::from_be_bytes([r[a as usize], r[a as usize + 1]]) as u32;
        let u24be = |a: u8| u24be(&r[a as usize..]) as u32;
        let width = u16be(H_PIXELS);
        let height = u16be(V_PIXELS);
        let stride16 = match u24be(LINE_STRIDE16) {
            0 => width * 2,
            s => s,
        };
        let mode = Mode {
            width,
            height,
            base16: u24be(BASE_OFFSET16),
            stride16,
            base8: u24be(BASE_OFFSET8),
            stride8: match u24be(LINE_STRIDE8) {
                0 => width,
                s => s,
            },
        };
        let old = self.mode;
        if (mode.width, mode.height, mode.base16, mode.stride16) != (old.width, old.height, old.base16, old.stride16) {
            // Another part of memory (or another layout) is on screen: diff all of it once.
            self.dirty.set_all(true);
            self.events.mode_changed = true;
        }
        self.mode = mode;
    }

    fn load_table(&mut self, s: &[u8]) -> Result<usize, ()> {
        let Some(t) = commands::parse_table(s)? else { return Ok(0) };
        if t.unknown_header {
            self.events.unknown_table_header = true;
        }
        self.set_tables(Arc::new(Tables::build(&t.entries)));
        self.table_command = Some(s[..t.consumed].into());
        Ok(t.consumed)
    }

    fn set_tables(&mut self, tables: Arc<Tables>) {
        if let Some(slot) = &self.table_slot {
            slot.set_shared(tables.clone());
        }
        self.tables = Some(tables);
        self.dirty.set_all(true);
        self.events.tables_loaded = true;
    }

    /// Records what a command writes (or may have written) in the dirty map
    /// (Comp16 writes exactly its count; Comp8 is only walked).
    #[inline]
    fn mark_written(&mut self, header: u16, s: &[u8]) {
        let (unit, slack) = match header {
            WRITE16 | COPY16 | COMP16 => (2, 0),
            FILL16 | RLX16 => (2, 512),
            WRITE8 | COPY8 => (1, 0),
            FILL8 | RLX8 => (1, 256),
            LOAD_TABLE => {
                self.dirty.set_all(true);
                return;
            }
            _ => return,
        };
        if s.len() < 4 {
            return; // nothing decoded yet
        }
        self.dirty.mark(u24be(s), wrap256(s[3]) * unit + slack);
    }

    /// Copies decoded pixels (from the parallel decoder's workers) into the
    /// framebuffer and marks them written.
    pub(crate) fn write_pixels(&mut self, dst: usize, pixels: &[u8]) {
        let fb: &mut [u8] = bytemuck::cast_slice_mut(&mut self.fb);
        fb[dst..dst + pixels.len()].copy_from_slice(pixels);
        self.dirty.mark(dst, pixels.len());
    }

    /// From now on every table load also goes to `slot` (the parallel
    /// decoder's workers), starting with the current tables.
    pub(crate) fn attach_table_slot(&mut self, slot: Arc<TableSlot>) {
        if let Some(t) = &self.tables {
            slot.set_shared(t.clone());
        }
        self.table_slot = Some(slot);
    }

    pub(crate) fn detach_table_slot(&mut self, slot: &Arc<TableSlot>) {
        if self.table_slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, slot)) {
            self.table_slot = None;
        }
    }

    // ----- State -----

    /// The geometry applied at the last register update.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The RGB565 plane on screen, or `None` while the host has not set a
    /// usable mode (stride under 16 pixels, no lines, or past the memory).
    pub fn frame16(&self) -> Option<Frame16<'_>> {
        let stride = self.mode.stride16 as usize / 2;
        let height = self.mode.height as usize;
        let base = self.mode.base16 as usize;
        let len = stride * height * 2;
        if stride < 16 || height == 0 || base + len > FB_LEN {
            return None;
        }
        let fb: &[u8] = bytemuck::cast_slice(&self.fb);
        Some(Frame16 { width: self.mode.width, height: height as u32, stride: stride as u32, base, bytes: &fb[base..base + len] })
    }

    /// The whole device memory: [`FB_LEN`] bytes (16 MiB plus slack). Replay
    /// checks hash all of it.
    pub fn framebuffer(&self) -> &[u8] {
        bytemuck::cast_slice(&self.fb)
    }

    pub fn dirty(&self) -> &DirtyMap {
        &self.dirty
    }

    /// The publisher diffs from it, then clears it (and resets `all`), or
    /// sets `all` when it could not read the frame.
    pub fn dirty_mut(&mut self) -> &mut DirtyMap {
        &mut self.dirty
    }

    /// Takes the events since the last call.
    pub fn take_events(&mut self) -> Events {
        std::mem::take(&mut self.events)
    }

    /// The events since the last [`Device::take_events`], without taking them.
    pub fn events_snapshot(&self) -> Events {
        self.events.clone()
    }

    /// The 256 register bytes.
    pub fn registers(&self) -> &[u8] {
        &self.ram[REGISTER_RAM_OFFSET..REGISTER_RAM_OFFSET + 256]
    }

    pub fn ram(&self) -> &[u8] {
        &self.ram
    }

    pub fn tables_loaded(&self) -> bool {
        self.tables.is_some()
    }

    // ----- Restart in place -----

    /// Writes what the host set up and drew (the vendor descriptor flag, the decompression
    /// table, the whole device memory, then [`Device::state_tail`]: the RAM with the
    /// registers and the applied mode), for [`Device::restore_state`] in the next process:
    /// the host keeps drawing on top of it without seeing a new device. About 16 MiB.
    pub fn save_state(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(STATE_MAGIC)?;
        out.write_all(&[self.vendor_descriptor_supported as u8])?;
        let table = self.table_command.as_deref().unwrap_or_default();
        out.write_all(&(table.len() as u32).to_le_bytes())?;
        out.write_all(table)?;
        out.write_all(self.framebuffer())?;
        out.write_all(&self.state_tail())
    }

    /// Commands that failed to decode since the device was created.
    pub fn decode_errors(&self) -> u64 {
        self.decode_errors
    }

    /// The last bytes of [`Device::save_state`]: what register writes change (the RAM, and
    /// the mode applied at the last frame sync, which the RAM alone does not give: RAM
    /// writes over ep0 do not apply). A caller rewrites them after applying frame syncs.
    pub fn state_tail(&self) -> Vec<u8> {
        let m = self.mode;
        let mut tail = self.ram.to_vec();
        for v in [m.width, m.height, m.base16, m.stride16, m.base8, m.stride8] {
            tail.extend(v.to_le_bytes());
        }
        tail
    }

    /// Takes over what [`Device::save_state`] wrote, with the dirty map set to "everything
    /// changed". On an error the device may be partly restored: start a new one.
    pub fn restore_state(&mut self, input: &mut impl std::io::Read) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        let invalid = |what: &str| Error::new(ErrorKind::InvalidData, format!("saved DisplayLink state: {what}"));
        let mut magic = [0u8; STATE_MAGIC.len()];
        input.read_exact(&mut magic)?;
        if magic != *STATE_MAGIC {
            return Err(invalid("unknown format"));
        }
        let mut header = [0u8; 5];
        input.read_exact(&mut header)?;
        let table_len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if table_len > 8 + 4096 * 9 {
            return Err(invalid("table too long"));
        }
        let mut table = vec![0u8; table_len];
        input.read_exact(&mut table)?;
        input.read_exact(bytemuck::cast_slice_mut(&mut self.fb))?;
        input.read_exact(&mut self.ram)?;
        let mut mode = [0u8; 24];
        input.read_exact(&mut mode)?;
        let [width, height, base16, stride16, base8, stride8] =
            std::array::from_fn(|i| u32::from_le_bytes(mode[i * 4..i * 4 + 4].try_into().expect("4 bytes")));
        self.vendor_descriptor_supported = header[0] != 0;
        self.tables = None;
        self.table_command = None;
        if !table.is_empty() && self.load_table(&table) != Ok(table.len()) {
            return Err(invalid("bad decompression table"));
        }
        self.mode = Mode { width, height, base16, stride16, base8, stride8 };
        self.dirty.set_all(true);
        self.events = Events { mode_changed: true, tables_loaded: self.tables.is_some(), ..Events::default() };
        Ok(())
    }

    // ----- USB -----

    /// The EDID bytes (with checksum) the host reads with request 0x02.
    pub fn edid(&self) -> &[u8; EDID_LEN] {
        &self.edid
    }

    pub fn set_edid(&mut self, edid: &Edid) {
        self.edid = edid.bytes();
    }

    /// The 0x5f vendor descriptor, for the FunctionFS descriptors and
    /// `GET_DESCRIPTOR` 0x5f00.
    pub fn vendor_descriptor(&self) -> VendorDescriptor {
        self.vendor_descriptor
    }

    pub fn vendor_descriptor_supported(&self) -> bool {
        self.vendor_descriptor_supported
    }

    /// Whether FunctionFS accepted the vendor descriptor (reported in the
    /// 0x06 flags; the gadget retries without it on EINVAL).
    pub fn set_vendor_descriptor_supported(&mut self, supported: bool) {
        self.vendor_descriptor_supported = supported;
    }

    /// Answers a control request on ep0. For OUT requests
    /// where [`ControlRequest::wants_out_data`] is true the caller reads the
    /// `length` data bytes from ep0 first and passes them as `data_out`.
    ///
    /// Device-recipient IN vendor requests: 0x02 EDID read (wIndex 0xa1 or
    /// 0x10a1, offset in the byte-swapped wValue), 0x04 RAM read at wIndex,
    /// 0x05 vendor descriptor checksum, 0x06 device flags; IN standard
    /// `GET_DESCRIPTOR` 0x5f00; OUT vendor 0x03 RAM write at wIndex, 0x12
    /// encryption key (ignored, see [`vendor::KNOWN_ENCRYPTION_KEYS`]) and
    /// 0x14 (ignored). RAM accesses past 64 KiB read zeros and drop writes.
    pub fn control(&mut self, req: &ControlRequest, data_out: &[u8]) -> ControlReply {
        if !req.is_device_recipient() {
            return ControlReply::Unhandled;
        }
        let len = req.length as usize;
        let ram_range = |index: u16| {
            let start = index as usize;
            (start + len <= RAM_LEN).then_some(start..start + len)
        };
        if req.is_direction_in() {
            if req.is_vendor() {
                match req.request {
                    0x02 if matches!(req.index, 0xa1 | 0x10a1) => {
                        return ControlReply::In(vendor::edid_response(&self.edid, req.value.swap_bytes() as u32, req.length));
                    }
                    0x04 => {
                        return ControlReply::In(match ram_range(req.index) {
                            Some(r) => self.ram[r].to_vec(),
                            None => vec![0; len],
                        });
                    }
                    0x05 => return ControlReply::In(self.vendor_descriptor.checksum().to_le_bytes().to_vec()),
                    0x06 => return ControlReply::In(vendor::device_flags(self.vendor_descriptor_supported).to_le_bytes().to_vec()),
                    _ => {}
                }
            } else if req.is_get_descriptor() && req.value == 0x5f00 {
                return ControlReply::In(self.vendor_descriptor.bytes().to_vec());
            }
        } else if req.wants_out_data() {
            if req.request == 0x03
                && let Some(r) = ram_range(req.index)
            {
                let n = data_out.len().min(len);
                self.ram[r.start..r.start + n].copy_from_slice(&data_out[..n]);
            }
            return ControlReply::Out;
        }
        ControlReply::Unhandled
    }
}

/// One WriteComp16 command through dldecode's nibble decoder.
#[inline(always)]
fn comp16(t: &Tables, s: &[u8], fb: &mut [u8]) -> usize {
    assert!(fb.len() >= FB_LEN);
    // SAFETY: dldecode::comp16 writes at most 256 pixels from a 24-bit
    // address plus 16 bytes it restores, all inside FB_LEN (checked above),
    // and reads `s` only within its length. It is the measured hot path
    // (most of the bytes of a desktop stream are Comp16).
    unsafe { dldecode::comp16(t, s, fb.as_mut_ptr()) }
}
