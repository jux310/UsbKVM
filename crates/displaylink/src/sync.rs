//! Frame-sync classification of whole transfers: whether one ends a frame and whether
//! it carries nothing but the frame sync.

/// Whether the last command of a transfer applies the registers (register
/// 0xff set to a non-zero value), ignoring trailing flush, no-op and padding
/// bytes: the host finished a frame with it.
///
/// A value of 0 (register lock) is trimmed with the padding, so it does not
/// match; a value of 0xaf is trimmed too, which only costs a wait for the
/// next sync.
pub fn ends_with_frame_sync(transfer: &[u8]) -> bool {
    let mut t = transfer;
    loop {
        while let [rest @ .., 0] = t {
            t = rest;
        }
        match t {
            [rest @ .., 0xaf, 0xa0] | [rest @ .., 0xaf, 0xaf] => t = rest,
            [rest @ .., 0xaf] => t = rest,
            _ => break,
        }
    }
    matches!(t, [.., 0xaf, 0x20, 0xff, v] if *v != 0)
}

/// True if the transfer can only be frame syncs: writes to register 0xff,
/// flushes, no-ops and padding. Idle Windows sends about 120 of these a
/// second; they change no pixels. Anything else, or anything unclear, is false.
/// A 0xaf left at the end is a no-op or the start of the next transfer's first command.
pub fn only_frame_sync(transfer: &[u8]) -> bool {
    let mut p = 0;
    while p < transfer.len() {
        let a = transfer[p];
        if a == 0 {
            p += 1;
            continue;
        }
        if a != 0xaf {
            return false;
        }
        let Some(&command) = transfer.get(p + 1) else { return true };
        match command {
            0x20 => {
                if p + 3 >= transfer.len() || transfer[p + 2] != 0xff {
                    return false;
                }
                p += 4;
            }
            0xa0 => p += 2,
            // A no-op is one byte: the second 0xaf may start a command.
            0xaf | 0 => p += 1,
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_with_sync() {
        assert!(ends_with_frame_sync(&[0xaf, 0x20, 0xff, 0x01]));
        assert!(ends_with_frame_sync(&[0xaf, 0x20, 0xff, 0x01, 0xaf, 0xa0, 0xaf, 0xaf, 0xaf, 0, 0]));
        assert!(!ends_with_frame_sync(&[0xaf, 0x20, 0xff, 0x00]));
        assert!(!ends_with_frame_sync(&[0xaf, 0x20, 0xfe, 0x01]));
        assert!(!ends_with_frame_sync(&[0x20, 0xff, 0x01]));
        assert!(!ends_with_frame_sync(&[]));
        // A trailing 0xaf is trimmed as a no-op even when it is the register value.
        assert!(!ends_with_frame_sync(&[0xaf, 0x20, 0xff, 0xaf]));
        assert!(ends_with_frame_sync(&[0x12, 0xaf, 0x20, 0xff, 0x05, 0xaf]));
    }

    #[test]
    fn only_sync() {
        assert!(only_frame_sync(&[]));
        assert!(only_frame_sync(&[0xaf, 0x20, 0xff, 0x00, 0xaf, 0x20, 0xff, 0x01, 0xaf, 0xa0, 0, 0, 0xaf, 0xaf, 0xaf, 0x00]));
        assert!(!only_frame_sync(&[0xaf, 0x20, 0x0f, 0x01]));
        assert!(!only_frame_sync(&[0xaf, 0x20, 0xff]));
        assert!(only_frame_sync(&[0xaf]));
        assert!(only_frame_sync(&[0xaf, 0xaf, 0x20, 0xff, 0x01, 0xaf, 0xaf, 0xaf]));
        assert!(!only_frame_sync(&[0xaf, 0xaf, 0x68, 0, 0, 0, 1, 0, 0]));
        assert!(!only_frame_sync(&[0xaf, 0x68, 0, 0, 0, 1, 0, 0]));
        assert!(!only_frame_sync(&[0x01]));
    }
}
