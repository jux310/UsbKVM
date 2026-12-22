//! Typing text while Caps Lock is on, for the layout files of the web UI and the daemon
//! (`kvm/kbd/<id>.json`), which describe the keys with it off.

const LEFT_SHIFT: u8 = 0xE1;
const ALT_GR: u8 = 0xE6;

/// The key positions of A-Z on a US keyboard: Caps Lock swaps their Shift on every layout.
const LETTERS: std::ops::RangeInclusive<u8> = 0x04..=0x1D;

/// The other keys whose Shift Caps Lock swaps, and those where it does so together with AltGr
/// (letters included): Windows sets this per key, not per letter. From the `VK_CAPITAL`
/// results of the kbdlayout.info XML files; a layout that is not here only has [`LETTERS`].
fn caps_lock_keys(layout: &str) -> (&'static [u8], &'static [u8]) {
    match layout {
        "kbdbr" | "kbdla" => (&[0x33], &[]),
        "kbdfr" => (&[0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x33, 0x34, 0x36, 0x37, 0x38], &[]),
        "kbdgr" => (&[0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2F, 0x30, 0x31, 0x33, 0x34, 0x36, 0x37], &[]),
        "kbdru" => (&[0x2F, 0x30, 0x33, 0x34, 0x35, 0x36, 0x37], &[]),
        "kbdsp" => (&[0x31, 0x33], &[]),
        "kbduk" => (&[], &[0x04, 0x08, 0x0C, 0x12, 0x18]),
        "kbdusx" => (&[], &[0x04, 0x07, 0x08, 0x0C, 0x0F, 0x11, 0x12, 0x13, 0x14, 0x17, 0x18, 0x1A, 0x1C, 0x1D, 0x36]),
        _ => (&[], &[]),
    }
}

/// Changes a chord of `layout` (HID usages pressed together, one step of a character) so that
/// it types with Caps Lock on what it types with it off: Shift is added or taken out when
/// Caps Lock acts on its key. Every step needs it, dead keys too.
pub fn undo_caps_lock(layout: &str, chord: &mut Vec<u8>) {
    let (plain, alt_gr) = caps_lock_keys(layout);
    let affected = |key: &u8| if chord.contains(&ALT_GR) { alt_gr.contains(key) } else { LETTERS.contains(key) || plain.contains(key) };
    if !chord.iter().any(affected) {
        return;
    }
    if chord.contains(&LEFT_SHIFT) {
        chord.retain(|usage| *usage != LEFT_SHIFT);
    } else {
        chord.insert(0, LEFT_SHIFT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_is_swapped_where_caps_lock_acts() {
        for (layout, chord, expected) in [
            ("kbdus", vec![0x04], vec![LEFT_SHIFT, 0x04]),
            ("kbdus", vec![LEFT_SHIFT, 0x04], vec![0x04]),
            ("kbdus", vec![0x1E], vec![0x1E]),
            ("kbdgr", vec![0x1E], vec![LEFT_SHIFT, 0x1E]),
            ("kbdgr", vec![ALT_GR, 0x14], vec![ALT_GR, 0x14]),
            ("kbdusx", vec![ALT_GR, 0x11], vec![LEFT_SHIFT, ALT_GR, 0x11]),
            ("kbdusx", vec![LEFT_SHIFT, ALT_GR, 0x11], vec![ALT_GR, 0x11]),
            ("another", vec![0x1D], vec![LEFT_SHIFT, 0x1D]),
        ] {
            let mut typed = chord.clone();
            undo_caps_lock(layout, &mut typed);
            assert_eq!(typed, expected, "{layout} {chord:?}");
        }
    }
}
