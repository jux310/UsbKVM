//! Device tests through the public API: registers and frame syncs, every
//! command's consumed bytes and dirty marks, Comp16/Comp8 against a bit-level
//! reference table walk, and the vendor control requests.

use displaylink::registers::*;
use displaylink::vendor::{ControlReply, ControlRequest, device_flags};
use displaylink::{DecodeError, Edid, FB_LEN, INITIAL_PIXEL, Step};

mod common;
use common::*;

fn reg(a: u8, v: u8) -> [u8; 4] {
    [0xaf, 0x20, a, v]
}

/// Register writes that set a mode: width x height, RGB565 plane at `base`
/// with `stride` bytes per line (0 = 2 * width).
fn mode_regs(width: u16, height: u16, base: u32, stride: u32) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend(reg(REGISTERS_UPDATE, 0));
    for (a, v) in [(H_PIXELS, width >> 8), (H_PIXELS + 1, width & 0xff), (V_PIXELS, height >> 8), (V_PIXELS + 1, height & 0xff)] {
        s.extend(reg(a, v as u8));
    }
    for (a, v) in [(BASE_OFFSET16, base), (LINE_STRIDE16, stride)] {
        s.extend(reg(a, (v >> 16) as u8));
        s.extend(reg(a + 1, (v >> 8) as u8));
        s.extend(reg(a + 2, v as u8));
    }
    s.extend(reg(REGISTERS_UPDATE, 1));
    s
}

#[test]
fn initial_state() {
    let d = device();
    assert_eq!(d.framebuffer().len(), FB_LEN);
    assert!(d.framebuffer().as_chunks::<2>().0.iter().all(|p| *p == INITIAL_PIXEL.to_le_bytes()));
    assert!(d.dirty().all());
    assert!(d.frame16().is_none());
    assert!(!d.tables_loaded());
}

#[test]
fn registers_lock_apply_and_sync() {
    let mut d = device();
    d.dirty_mut().set_all(false);
    // Locked (0xff = 0): writes are stored, not applied.
    assert!(!d.set_register(H_PIXELS + 1, 64));
    assert_eq!(d.registers()[H_PIXELS as usize + 1], 64);
    assert_eq!(d.mode().width, 0);
    assert!(!d.dirty().all());
    // 0xff non-zero applies them: a frame sync, and a mode change.
    assert!(d.set_register(REGISTERS_UPDATE, 1));
    assert_eq!(d.mode().width, 64);
    assert_eq!(d.mode().stride16, 128);
    assert_eq!(d.mode().stride8, 64);
    assert!(d.dirty().all());
    let e = d.take_events();
    assert_eq!((e.frame_syncs, e.mode_changed), (1, true));
    // Unlocked: every write applies at once, without a sync.
    d.dirty_mut().set_all(false);
    assert!(!d.set_register(V_PIXELS + 1, 2));
    assert_eq!(d.mode().height, 2);
    assert!(d.dirty().all());
    let e = d.take_events();
    assert_eq!((e.frame_syncs, e.mode_changed), (0, true));
    // The same geometry again: no mode change, so no full diff.
    d.dirty_mut().set_all(false);
    assert!(d.set_register(REGISTERS_UPDATE, 5));
    assert!(!d.dirty().all());
    assert!(!d.take_events().mode_changed);
    // Writing 0 to 0xff locks again without applying.
    assert!(!d.set_register(REGISTERS_UPDATE, 0));
    assert!(!d.set_register(V_PIXELS + 1, 9));
    assert_eq!(d.mode().height, 2);
    // Registers live in RAM at 0xc300.
    assert_eq!(d.ram()[REGISTER_RAM_OFFSET + V_PIXELS as usize + 1], 9);
}

#[test]
fn frame16_geometry() {
    let mut d = device();
    let s = mode_regs(100, 4, 0x1000, 256);
    assert_eq!(d.process(&s), s.len());
    let f = d.frame16().unwrap();
    assert_eq!((f.width, f.height, f.stride, f.base), (100, 4, 128, 0x1000));
    assert_eq!(f.bytes.len(), 128 * 4 * 2);
    assert_eq!(f.pixels().unwrap()[0], INITIAL_PIXEL);
    // Odd base: bytes only.
    let s = mode_regs(100, 4, 0x1001, 0);
    d.process(&s);
    let f = d.frame16().unwrap();
    assert_eq!((f.stride, f.base), (100, 0x1001));
    assert!(f.pixels().is_none());
    // Too narrow, or past the memory.
    d.process(&mode_regs(15, 4, 0, 0));
    assert!(d.frame16().is_none());
    d.process(&mode_regs(1920, 1080, 0xff_0000, 0));
    assert!(d.frame16().is_none());
}

#[test]
fn set_register_runs_and_syncs() {
    let mut d = device();
    let mut s = Vec::new();
    s.extend(reg(H_PIXELS + 1, 32));
    s.extend(reg(REGISTERS_UPDATE, 1));
    s.extend(reg(V_PIXELS + 1, 3));
    s.extend(reg(REGISTERS_UPDATE, 1));
    s.extend([0xaf, 0x20, 0xff]); // incomplete: carried
    assert_eq!(d.process(&s), 16);
    assert_eq!(d.take_events().frame_syncs, 2);

    // process_until_sync stops right after each sync and adds up to process.
    let mut d = device();
    assert_eq!(d.process_until_sync(&s), Step { consumed: 8, sync: true });
    assert_eq!(d.mode().width, 32);
    assert_eq!(d.registers()[V_PIXELS as usize + 1], 0);
    assert_eq!(d.process_until_sync(&s[8..]), Step { consumed: 8, sync: true });
    assert_eq!(d.process_until_sync(&s[16..]), Step { consumed: 0, sync: false });
    assert_eq!(d.mode().height, 3);
}

#[test]
fn padding_noop_flush_and_incomplete() {
    let mut d = device();
    assert_eq!(d.process(&[]), 0);
    assert_eq!(d.process(&[0xaf]), 0);
    assert_eq!(d.process(&[0, 0, 0xaf, 0xa0, 0xaf, 0xaf, 0xa0, 0x00, 0xaf, 0xa0]), 10);
    // 0xaf 0x00 is not a command (0x00 0xaf is padding).
    assert_eq!(d.process(&[0xaf, 0x00, 0xaf, 0xa0]), 4);
    assert_eq!(d.take_events().errors, 1);
    // A single byte left over is not processed.
    assert_eq!(d.process(&[0, 0, 0]), 2);
    // The first command incomplete: 0 (the sequential decoder then drops the bytes).
    assert_eq!(d.process(&[0xaf, 0x68, 0, 0, 0, 2, 1, 2]), 0);
    // An incomplete command after a complete one: its offset.
    assert_eq!(d.process(&[0xaf, 0xa0, 0xaf, 0x68, 0, 0, 0, 2, 1, 2]), 2);
    assert_eq!(d.take_events().errors, 0);
}

#[test]
fn unknown_and_invalid_commands_drop_the_rest() {
    let mut d = device();
    let s = [0xaf, 0xa0, 0xaf, 0x99, 1, 2, 3];
    assert_eq!(d.process(&s), s.len());
    let e = d.take_events();
    assert_eq!(e.errors, 1);
    assert_eq!(e.last_error, Some(DecodeError::UnknownCommand { header: 0x99af, offset: 2 }));
    // Comp16 and Comp8 before any table.
    for cmd in [0x78, 0x70] {
        let s = [0xaf, cmd, 0, 0, 0, 1, 0, 0];
        assert_eq!(d.process(&s), s.len());
        assert_eq!(d.take_events().last_error, Some(DecodeError::NoTables { offset: 0 }));
    }
    // A table length out of range.
    let s = [0xaf, 0xe0, 0x26, 0x38, 0x71, 0xcd, 0, 0, 0, 15, 0, 0];
    assert_eq!(d.process(&s), s.len());
    assert_eq!(d.take_events().last_error, Some(DecodeError::BadTable { offset: 0 }));
    assert!(!d.tables_loaded());
}

/// Every uncompressed command: framebuffer result, consumed bytes and dirty marks.
#[test]
fn commands_write_and_mark() {
    let mut d = device();
    let cases: Vec<(Vec<u8>, usize, (usize, usize))> = vec![
        // (stream, consumed, marked byte range)
        (vec![0xaf, 0x60, 0, 0x10, 0, 3, 1, 2, 3], 9, (0x1000, 3)),
        (vec![0xaf, 0x68, 0, 0x20, 0, 2, 0x12, 0x34, 0x56, 0x78], 10, (0x2000, 4)),
        (vec![0xaf, 0x61, 0, 0x30, 0, 4, 4, 0x55], 8, (0x3000, 4 + 256)),
        (vec![0xaf, 0x69, 0, 0x40, 0, 2, 2, 0xab, 0xcd], 9, (0x4000, 4 + 512)), // big-endian 0xabcd
        (vec![0xaf, 0x62, 0, 0x50, 0, 3, 0, 0x10, 0], 9, (0x5000, 3)),
        (vec![0xaf, 0x6a, 0, 0x60, 0, 2, 0, 0x20, 0], 9, (0x6000, 4)),
        (vec![0xaf, 0x63, 0, 0x70, 0, 3, 1, 7, 2], 9, (0x7000, 3 + 256)),
        (vec![0xaf, 0x6b, 0, 0x80, 0, 3, 1, 0x12, 0x34, 2], 10, (0x8000, 6 + 512)),
    ];
    for (s, consumed, (start, len)) in &cases {
        d.dirty_mut().set_all(false);
        d.dirty_mut().clear();
        assert_eq!(d.process(s), *consumed, "{s:02x?}");
        let expected = (start + len - 1) / 64 - start / 64 + 1;
        assert_eq!(marked(d.dirty()), (expected, start / 64, (start + len - 1) / 64), "{s:02x?}");
    }
    let fb = d.framebuffer();
    assert_eq!(&fb[0x1000..0x1005], &[1, 2, 3, 0x07, 0xe0]); // then the initial pixels, e0 07
    assert_eq!(&fb[0x2000..0x2004], &[0x34, 0x12, 0x78, 0x56]);
    assert_eq!(&fb[0x3000..0x3005], &[0x55, 0x55, 0x55, 0x55, 0xe0]);
    assert_eq!(&fb[0x4000..0x4004], &[0xcd, 0xab, 0xcd, 0xab]);
    assert_eq!(&fb[0x5000..0x5003], &[1, 2, 3]);
    assert_eq!(&fb[0x6000..0x6004], &[0x34, 0x12, 0x78, 0x56]);
    assert_eq!(&fb[0x7000..0x7005], &[7, 7, 7, 0x07, 0xe0]);
    assert_eq!(&fb[0x8000..0x8008], &[0x34, 0x12, 0x34, 0x12, 0x34, 0x12, 0xe0, 0x07]);

    // Incomplete commands are marked too (they may have written part of it)...
    d.dirty_mut().clear();
    assert_eq!(d.process(&[0xaf, 0x69, 0, 0x90, 0, 9, 2, 1, 1]), 0);
    assert_eq!(marked(d.dirty()), (9, 0x9000 / 64, (0x9000 + 18 + 512 - 1) / 64));
    assert_eq!(&d.framebuffer()[0x9000..0x9004], &[1, 1, 1, 1]);
    // ...once their address and count are there.
    d.dirty_mut().clear();
    assert_eq!(d.process(&[0xaf, 0x69, 0, 0x90, 0]), 0);
    assert!(d.dirty().is_empty());
}

// ----- Compressed writes -----

#[test]
fn comp16_and_comp8_match_the_reference_walk() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for round in 0..40 {
        let length = 16 + rng.below(100) as usize;
        let table = random_table(&mut rng, length);
        let mut d = device();
        let load = table_command(&table);
        d.dirty_mut().set_all(false);
        assert_eq!(d.process(&load[..load.len() - 1]), 0); // incomplete
        assert!(d.dirty().all(), "an incomplete table load still marks everything");
        d.dirty_mut().set_all(false);
        assert_eq!(d.process(&load), load.len());
        assert!(d.tables_loaded() && d.dirty().all());
        assert!(d.take_events().tables_loaded);
        for _ in 0..20 {
            let addr = rng.below(1 << 24) as usize & !1;
            let count = rng.byte();
            let mut cmd = vec![(addr >> 16) as u8, (addr >> 8) as u8, addr as u8, count];
            cmd.extend((0..1200).map(|_| rng.byte()));
            let Some((used, pixels)) = reference_comp(&table, 8, &cmd) else { continue };
            let mut s = vec![0xaf, 0x78];
            s.extend(&cmd[..used]);
            s.extend([0xaf, 0xa0]);
            let before: Vec<u8> = d.framebuffer()[addr + pixels.len() * 2..addr + pixels.len() * 2 + 32].to_vec();
            d.dirty_mut().clear();
            assert_eq!(d.process(&s), s.len(), "round {round}");
            let got: Vec<u16> = d.framebuffer()[addr..addr + pixels.len() * 2].as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
            assert_eq!(got, pixels, "round {round}");
            assert_eq!(&d.framebuffer()[addr + pixels.len() * 2..addr + pixels.len() * 2 + 32], &before[..], "bytes past the command restored");
            assert_eq!(marked(d.dirty()).0, (addr + pixels.len() * 2 - 1) / 64 - addr / 64 + 1);
            // Cut anywhere inside: incomplete.
            let cut = 2 + rng.below(used as u64 - 1) as usize;
            assert_eq!(d.process(&s[..cut]), 0);

            // Comp8 is only walked from node 0: same length, no pixels.
            if let Some((used8, _)) = reference_comp(&table, 0, &cmd) {
                let mut s = vec![0xaf, 0x70];
                s.extend(&cmd[..used8]);
                let fb = d.framebuffer()[addr..addr + 512].to_vec();
                d.dirty_mut().clear();
                assert_eq!(d.process(&s), s.len(), "round {round} comp8");
                assert_eq!(&d.framebuffer()[addr..addr + 512], &fb[..]);
                assert!(d.dirty().is_empty());
                assert_eq!(d.process(&s[..s.len() - 1]), 0);
            }
        }
    }
}

// ----- Vendor requests -----

fn req(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> ControlRequest {
    ControlRequest { request_type, request, value, index, length }
}

#[test]
fn edid_reads() {
    let mut d = device();
    let edid = Edid::usbkvm().bytes();
    assert_eq!(d.edid(), &edid);
    // wIndex 0xa1 (wLength 2) and 0x10a1 (up to 64); the offset is the byte-swapped wValue.
    let ControlReply::In(r) = d.control(&req(0xc0, 0x02, 0x0000, 0xa1, 2), &[]) else { panic!() };
    assert_eq!(r, vec![0, edid[0]]);
    let ControlReply::In(r) = d.control(&req(0xc0, 0x02, 0x4000, 0x10a1, 65), &[]) else { panic!() };
    assert_eq!(r[0], 0);
    assert_eq!(&r[1..], &edid[64..128]);
    let ControlReply::In(r) = d.control(&req(0xc0, 0x02, 0x7f00, 0xa1, 2), &[]) else { panic!() };
    assert_eq!(r, vec![0, edid[127]]);
    // Past the end: status 1, zeros.
    let ControlReply::In(r) = d.control(&req(0xc0, 0x02, 0x4100, 0x10a1, 65), &[]) else { panic!() };
    assert_eq!(r.len(), 65);
    assert_eq!(r[0], 1);
    assert!(r[1..].iter().all(|&b| b == 0));
    let ControlReply::In(r) = d.control(&req(0xc0, 0x02, 0x8000, 0xa1, 2), &[]) else { panic!() };
    assert_eq!(r, vec![1, 0]);
    // Another wIndex is not an EDID read.
    assert_eq!(d.control(&req(0xc0, 0x02, 0, 0x00a2, 2), &[]), ControlReply::Unhandled);
    // A new EDID is served at once.
    let mut e = Edid::usbkvm();
    e.manufacturer_product = 7;
    d.set_edid(&e);
    let ControlReply::In(r) = d.control(&req(0xc0, 0x02, 0x0a00, 0xa1, 2), &[]) else { panic!() };
    assert_eq!(r, vec![0, 7]);
}

#[test]
fn ram_reads_and_writes() {
    let mut d = device();
    let w = req(0x40, 0x03, 0, 0x1234, 4);
    assert!(w.wants_out_data());
    assert_eq!(d.control(&w, &[1, 2, 3, 4]), ControlReply::Out);
    assert_eq!(d.control(&req(0xc0, 0x04, 0, 0x1233, 6), &[]), ControlReply::In(vec![0, 1, 2, 3, 4, 0]));
    // Past 64 KiB: zeros, writes dropped.
    assert_eq!(d.control(&req(0xc0, 0x04, 0, 0xfffe, 4), &[]), ControlReply::In(vec![0; 4]));
    assert_eq!(d.control(&req(0x40, 0x03, 0, 0xfffe, 4), &[9; 4]), ControlReply::Out);
    assert_eq!(&d.ram()[0xfffe..], &[0, 0]);
    // The registers are RAM too (stored, not applied).
    assert_eq!(d.control(&req(0x40, 0x03, 0, (REGISTER_RAM_OFFSET + H_PIXELS as usize) as u16, 2), &[0, 64]), ControlReply::Out);
    assert_eq!(d.registers()[H_PIXELS as usize + 1], 64);
    assert_eq!(d.mode().width, 0);
}

#[test]
fn checksum_flags_descriptor_and_keys() {
    let mut d = device();
    // 3613: the checksum loop computed independently (Python) on these 26 bytes.
    let desc = d.vendor_descriptor().bytes();
    assert_eq!(desc.to_vec(), vec![0x1a, 0x5f, 1, 0, 0x18, 0, 2, 4, 0, 0xa4, 0x1f, 0, 1, 2, 4, 0x80, 7, 0, 0, 2, 2, 4, 0x38, 4, 0, 0]);
    assert_eq!(d.control(&req(0xc0, 0x05, 0, 2, 4), &[]), ControlReply::In(3613i32.to_le_bytes().to_vec()));
    assert_eq!(d.control(&req(0xc0, 0x06, 0, 0, 4), &[]), ControlReply::In(0xf000_5000u32.to_le_bytes().to_vec()));
    d.set_vendor_descriptor_supported(true);
    assert_eq!(d.control(&req(0xc0, 0x06, 0, 0, 4), &[]), ControlReply::In(0xf000_5001u32.to_le_bytes().to_vec()));
    assert_eq!(device_flags(true), 0xf000_5001);
    // GET_DESCRIPTOR 0x5f00 (standard, device, IN).
    assert_eq!(d.control(&req(0x80, 0x06, 0x5f00, 0, 255), &[]), ControlReply::In(desc.to_vec()));
    assert_eq!(d.control(&req(0x80, 0x06, 0x0100, 0, 18), &[]), ControlReply::Unhandled);
    // 0x12 (encryption key) and 0x14 consume their data and do nothing.
    for r in [0x12, 0x14] {
        let q = req(0x40, r, 0, 0, 16);
        assert!(q.wants_out_data());
        assert_eq!(d.control(&q, &[0; 16]), ControlReply::Out);
    }
    // Not device-recipient, unknown vendor requests.
    assert_eq!(d.control(&req(0xc1, 0x06, 0, 0, 4), &[]), ControlReply::Unhandled);
    assert_eq!(d.control(&req(0xc0, 0x07, 0, 0, 4), &[]), ControlReply::Unhandled);
    assert!(!req(0x40, 0x07, 0, 0, 4).wants_out_data());
    assert_eq!(d.control(&req(0x40, 0x07, 0, 0, 4), &[]), ControlReply::Unhandled);
}

// ----- Restart in place -----

/// Compressed writes (Comp16, header 0xaf78) from the reference walk, as one stream.
fn comp16_stream(rng: &mut Rng, table: &[(u16, u16)], commands: usize) -> Vec<u8> {
    let mut s = Vec::new();
    while s.len() < commands * 8 {
        let addr = rng.below(1 << 23) as usize & !1;
        let mut cmd = vec![(addr >> 16) as u8, (addr >> 8) as u8, addr as u8, rng.byte()];
        cmd.extend((0..1200).map(|_| rng.byte()));
        let Some((used, _)) = reference_comp(table, 8, &cmd) else { continue };
        s.extend([0xaf, 0x78]);
        s.extend(&cmd[..used]);
    }
    s
}

#[test]
fn saved_state_restores_the_screen_mode_and_tables() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let table = random_table(&mut rng, 64);
    let mut old = device();
    old.set_vendor_descriptor_supported(true);
    let mut setup = mode_regs(1600, 900, 0x1000, 0);
    setup.extend(table_command(&table));
    setup.extend(comp16_stream(&mut rng, &table, 50));
    assert_eq!(old.process(&setup), setup.len());

    // RAM writes over ep0 change the registers without applying them: the mode stays.
    let applied = old.mode();
    let width_register = displaylink::registers::REGISTER_RAM_OFFSET as u16 + H_PIXELS as u16;
    let write = ControlRequest { request_type: 0x40, request: 0x03, value: 0, index: width_register, length: 2 };
    assert_eq!(old.control(&write, &[0x02, 0x80]), ControlReply::Out);
    assert_eq!(old.mode(), applied);

    let mut saved = Vec::new();
    old.save_state(&mut saved).unwrap();
    assert!(saved.ends_with(&old.state_tail()));
    let mut new = device();
    new.restore_state(&mut &saved[..]).unwrap();
    assert_eq!(new.framebuffer(), old.framebuffer());
    assert_eq!(new.registers(), old.registers());
    assert_eq!(new.mode(), old.mode());
    assert!(new.tables_loaded() && new.dirty().all());
    assert_eq!(device_flags(true).to_le_bytes(), device_flags_of(&mut new));
    let e = new.take_events();
    assert!(e.mode_changed && e.tables_loaded && e.frame_syncs == 0);

    // The host goes on drawing with the tables it loaded before: both decode the same.
    let more = comp16_stream(&mut rng, &table, 50);
    assert_eq!(old.process(&more), more.len());
    assert_eq!(new.process(&more), more.len());
    assert_eq!(new.framebuffer(), old.framebuffer());

    // A device the host never set up saves and restores too; anything else is refused.
    let mut blank = Vec::new();
    device().save_state(&mut blank).unwrap();
    let mut restored = device();
    restored.restore_state(&mut &blank[..]).unwrap();
    assert!(!restored.tables_loaded() && restored.frame16().is_none());
    assert!(device().restore_state(&mut &saved[..saved.len() - 1]).is_err());
    let mut wrong = saved.clone();
    wrong[0] ^= 1;
    assert!(device().restore_state(&mut &wrong[..]).is_err());
}

/// The 0x06 flags the device answers.
fn device_flags_of(d: &mut displaylink::Device) -> [u8; 4] {
    match d.control(&ControlRequest { request_type: 0xc0, request: 0x06, value: 0, index: 0, length: 4 }, &[]) {
        ControlReply::In(b) => b.try_into().unwrap(),
        other => panic!("{other:?}"),
    }
}
