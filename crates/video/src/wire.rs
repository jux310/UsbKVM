//! Framing of the rect stream, as the web UI parses it (`crates/webui/src/video/mjpeg.rs`),
//! and the NAL types of an H.264 access unit.

/// Rect stream header: screen width, screen height, rect x, rect y (u16 LE), then the
/// image length (u32 LE).
pub const RECT_HEADER_SIZE: usize = 12;

pub fn rect_header(screen_width: usize, screen_height: usize, x: usize, y: usize, length: usize) -> [u8; RECT_HEADER_SIZE] {
    let mut h = [0u8; RECT_HEADER_SIZE];
    h[0..2].copy_from_slice(&(screen_width as u16).to_le_bytes());
    h[2..4].copy_from_slice(&(screen_height as u16).to_le_bytes());
    h[4..6].copy_from_slice(&(x as u16).to_le_bytes());
    h[6..8].copy_from_slice(&(y as u16).to_le_bytes());
    h[8..12].copy_from_slice(&(length as u32).to_le_bytes());
    h
}

/// One parsed rect stream record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RectRecord<'a> {
    pub screen_width: u16,
    pub screen_height: u16,
    pub x: u16,
    pub y: u16,
    pub image: &'a [u8],
}

/// Splits rect stream bytes into records. Returns None on a truncated record.
pub fn parse_rects(mut data: &[u8]) -> Option<Vec<RectRecord<'_>>> {
    let mut records = Vec::new();
    while !data.is_empty() {
        if data.len() < RECT_HEADER_SIZE {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
        let length = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
        if data.len() < RECT_HEADER_SIZE + length {
            return None;
        }
        records.push(RectRecord {
            screen_width: u16_at(0),
            screen_height: u16_at(2),
            x: u16_at(4),
            y: u16_at(6),
            image: &data[RECT_HEADER_SIZE..RECT_HEADER_SIZE + length],
        });
        data = &data[RECT_HEADER_SIZE + length..];
    }
    Some(records)
}

/// NAL unit types of an Annex B access unit, in order.
pub fn h264_nal_types(access_unit: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 3 < access_unit.len() {
        if access_unit[i] == 0 && access_unit[i + 1] == 0 && access_unit[i + 2] == 1 {
            types.push(access_unit[i + 3] & 0x1f);
            i += 3;
        } else {
            i += 1;
        }
    }
    types
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_header_bytes() {
        let h = rect_header(1920, 1080, 32, 64, 0x0102_0304);
        assert_eq!(h, [0x80, 0x07, 0x38, 0x04, 0x20, 0x00, 0x40, 0x00, 0x04, 0x03, 0x02, 0x01]);
    }

    #[test]
    fn parse_round_trip() {
        let mut data = Vec::new();
        data.extend_from_slice(&rect_header(800, 600, 0, 32, 3));
        data.extend_from_slice(&[1, 2, 3]);
        data.extend_from_slice(&rect_header(800, 600, 64, 0, 0));
        let r = parse_rects(&data).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].screen_width, r[0].screen_height, r[0].x, r[0].y, r[0].image), (800, 600, 0, 32, &[1u8, 2, 3][..]));
        assert_eq!((r[1].x, r[1].image.len()), (64, 0));
        assert!(parse_rects(&data[..data.len() - 1]).is_none());
    }

    #[test]
    fn nal_types_in_order() {
        assert_eq!(h264_nal_types(&[0, 0, 0, 1, 0x67, 0, 0, 1, 0x65]), [7, 5]);
    }
}
