//! Stream framing (changed rectangles, H.264 frames), byte-compatible
//! with the web UI's parsers (`crates/webui/src/video/`).

/// Rect stream header: screen width, screen height, rect x, rect y (u16 LE), then the
/// image length (u32 LE).
pub const RECT_HEADER_SIZE: usize = 12;

/// H.264 stream header: screen width, height (u16 LE), flags (u32 LE, bit 0 =
/// keyframe), access unit length (u32 LE).
pub const H264_HEADER_SIZE: usize = 12;

pub const H264_KEY_FRAME_FLAG: u32 = 1;

pub fn rect_header(screen_width: usize, screen_height: usize, x: usize, y: usize, length: usize) -> [u8; RECT_HEADER_SIZE] {
    let mut h = [0u8; RECT_HEADER_SIZE];
    h[0..2].copy_from_slice(&(screen_width as u16).to_le_bytes());
    h[2..4].copy_from_slice(&(screen_height as u16).to_le_bytes());
    h[4..6].copy_from_slice(&(x as u16).to_le_bytes());
    h[6..8].copy_from_slice(&(y as u16).to_le_bytes());
    h[8..12].copy_from_slice(&(length as u32).to_le_bytes());
    h
}

pub fn h264_header(width: usize, height: usize, key_frame: bool, length: usize) -> [u8; H264_HEADER_SIZE] {
    let mut h = [0u8; H264_HEADER_SIZE];
    h[0..2].copy_from_slice(&(width as u16).to_le_bytes());
    h[2..4].copy_from_slice(&(height as u16).to_le_bytes());
    h[4..8].copy_from_slice(&(if key_frame { H264_KEY_FRAME_FLAG } else { 0 }).to_le_bytes());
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

/// Splits rect stream bytes the way mjpeg.js reads them. Returns None on a truncated
/// record.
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

/// One parsed H.264 stream record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H264Record<'a> {
    pub width: u16,
    pub height: u16,
    pub key_frame: bool,
    pub access_unit: &'a [u8],
}

/// Splits H.264 stream bytes the way h264.js reads them.
pub fn parse_h264(mut data: &[u8]) -> Option<Vec<H264Record<'_>>> {
    let mut records = Vec::new();
    while !data.is_empty() {
        if data.len() < H264_HEADER_SIZE {
            return None;
        }
        let flags = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let length = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
        if data.len() < H264_HEADER_SIZE + length {
            return None;
        }
        records.push(H264Record {
            width: u16::from_le_bytes([data[0], data[1]]),
            height: u16::from_le_bytes([data[2], data[3]]),
            key_frame: flags & H264_KEY_FRAME_FLAG != 0,
            access_unit: &data[H264_HEADER_SIZE..H264_HEADER_SIZE + length],
        });
        data = &data[H264_HEADER_SIZE + length..];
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
    fn h264_header_bytes() {
        assert_eq!(h264_header(1600, 900, true, 70000), [0x40, 0x06, 0x84, 0x03, 1, 0, 0, 0, 0x70, 0x11, 0x01, 0x00]);
        assert_eq!(h264_header(1600, 900, false, 5)[4..8], [0, 0, 0, 0]);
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

        let mut h = Vec::new();
        h.extend_from_slice(&h264_header(640, 480, true, 9));
        h.extend_from_slice(&[0, 0, 0, 1, 0x67, 0, 0, 1, 0x65]);
        let r = parse_h264(&h).unwrap();
        assert!(r[0].key_frame && r[0].width == 640);
        assert_eq!(h264_nal_types(r[0].access_unit), vec![7, 5]);
    }
}
