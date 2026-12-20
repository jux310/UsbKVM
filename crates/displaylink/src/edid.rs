//! EDID 1.3 base block, built from fields into its 128 bytes.

pub const EDID_LEN: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BitDepth {
    #[default]
    Undefined = 0,
    Six = 1,
    Eight = 2,
    Ten = 3,
    Twelve = 4,
    Fourteen = 5,
    Sixteen = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InterfaceType {
    #[default]
    Undefined = 0,
    Dvi = 1,
    HdmiA = 2,
    HdmiB = 3,
    Mddi = 4,
    DisplayPort = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AspectRatio {
    Aspect16x10 = 0,
    Aspect4x3 = 1,
    Aspect5x4 = 2,
    Aspect16x9 = 3,
}

/// A standard timing (2 bytes); [`StandardTiming::UNUSED`] is `01 01`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandardTiming([u8; 2]);

impl StandardTiming {
    pub const UNUSED: StandardTiming = StandardTiming([1, 1]);

    /// `x_resolution` 256..=2288, `vertical_frequency` 60..=123 (panics
    /// otherwise).
    pub fn new(x_resolution: u16, aspect: AspectRatio, vertical_frequency: u8) -> Self {
        assert!((256..=2288).contains(&x_resolution), "x resolution {x_resolution}");
        assert!((60..=123).contains(&vertical_frequency), "vertical frequency {vertical_frequency}");
        StandardTiming([(x_resolution / 8 - 31) as u8, ((aspect as u8) << 6) | (vertical_frequency - 60)])
    }

    pub fn bytes(self) -> [u8; 2] {
        self.0
    }
}

/// Detailed timing descriptor (18 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimingDescriptor {
    /// In 10 kHz units.
    pub pixel_clock: u16,
    pub horizontal_active_pixels: u16,
    pub horizontal_blanking_pixels: u16,
    pub vertical_active_lines: u16,
    pub vertical_blanking_lines: u16,
    pub horizontal_front_porch: u16,
    pub horizontal_sync_pulse_pixels: u16,
    pub vertical_front_porch: u8,
    pub vertical_sync_pulse_lines: u8,
    /// Millimetres.
    pub horizontal_image_size: u16,
    pub vertical_image_size: u16,
    pub horizontal_border_pixels: u8,
    pub vertical_border_lines: u8,
    pub interlaced: bool,
    /// Digital separate sync: bits 4 and 3 of byte 17 (bits 60 and 59 of the
    /// second 64-bit half). With only bit 4 the descriptor says digital
    /// composite sync.
    pub digital_sync: bool,
}

impl TimingDescriptor {
    pub fn bytes(&self) -> [u8; 18] {
        let mut b0: u64 = 0;
        let mut b1: u64 = 0;
        let set = |bits: &mut u64, pos: u32, size: u32, v: u64| {
            let mask = ((1u64 << size) - 1) << pos;
            *bits = (*bits & !mask) | ((v << pos) & mask);
        };
        let (ha, hb) = (self.horizontal_active_pixels as u64, self.horizontal_blanking_pixels as u64);
        let (va, vb) = (self.vertical_active_lines as u64, self.vertical_blanking_lines as u64);
        set(&mut b0, 0, 8, ha & 0xff);
        set(&mut b0, 20, 4, (ha >> 8) & 0xf);
        set(&mut b0, 8, 8, hb & 0xff);
        set(&mut b0, 16, 4, (hb >> 8) & 0xf);
        set(&mut b0, 24, 8, va & 0xff);
        set(&mut b0, 44, 4, (va >> 8) & 0xf);
        set(&mut b0, 32, 8, vb & 0xff);
        set(&mut b0, 40, 4, (vb >> 8) & 0xf);
        let (hfp, hsp) = (self.horizontal_front_porch as u64, self.horizontal_sync_pulse_pixels as u64);
        set(&mut b0, 48, 8, hfp & 0xff);
        set(&mut b1, 14, 2, (hfp >> 8) & 3);
        set(&mut b0, 56, 8, hsp & 0xff);
        set(&mut b1, 12, 2, (hsp >> 8) & 3);
        let (vfp, vsp) = (self.vertical_front_porch as u64, self.vertical_sync_pulse_lines as u64);
        set(&mut b1, 4, 4, vfp & 0xf);
        set(&mut b1, 10, 2, (vfp >> 4) & 3);
        set(&mut b1, 0, 4, vsp & 0xf);
        set(&mut b1, 8, 2, (vsp >> 4) & 3);
        let (his, vis) = (self.horizontal_image_size as u64, self.vertical_image_size as u64);
        set(&mut b1, 16, 8, his & 0xff);
        set(&mut b1, 36, 4, (his >> 8) & 0xf);
        set(&mut b1, 24, 8, vis & 0xff);
        set(&mut b1, 32, 4, (vis >> 8) & 0xf);
        set(&mut b1, 40, 8, self.horizontal_border_pixels as u64);
        set(&mut b1, 48, 8, self.vertical_border_lines as u64);
        set(&mut b1, 63, 1, self.interlaced as u64);
        set(&mut b1, 60, 1, self.digital_sync as u64);
        set(&mut b1, 59, 1, self.digital_sync as u64);
        let mut out = [0u8; 18];
        out[0..2].copy_from_slice(&self.pixel_clock.to_le_bytes());
        out[2..10].copy_from_slice(&b0.to_le_bytes());
        out[10..18].copy_from_slice(&b1.to_le_bytes());
        out
    }
}

/// Display descriptor (18 bytes) with an optional text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorDescriptor {
    pub descriptor_type: u8,
    pub text: Vec<u8>,
}

impl MonitorDescriptor {
    pub const DUMMY_IDENTIFIER: u8 = 0x10;
    pub const MONITOR_NAME: u8 = 0xfc;

    pub fn dummy() -> Self {
        MonitorDescriptor { descriptor_type: Self::DUMMY_IDENTIFIER, text: Vec::new() }
    }

    /// Up to 13 printable ASCII characters (panics otherwise). The text is
    /// followed by zero bytes, not by the line feed and spaces of the EDID spec.
    pub fn with_text(descriptor_type: u8, text: &str) -> Self {
        assert!(text.len() <= 13 && text.bytes().all(|c| (32..=126).contains(&c)), "descriptor text {text:?}");
        MonitorDescriptor { descriptor_type, text: text.as_bytes().to_vec() }
    }

    pub fn bytes(&self) -> [u8; 18] {
        let mut out = [0u8; 18];
        out[3] = self.descriptor_type;
        out[5..5 + self.text.len()].copy_from_slice(&self.text);
        out
    }
}

/// EDID fields; [`Edid::bytes`] lays them out with the checksum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edid {
    /// Little-endian in memory, so 0xD041 is "PNP" in the EDID's big-endian order.
    pub manufacturer_id: u16,
    pub manufacturer_product: u16,
    pub serial_number: u32,
    pub manufactured_week: u8,
    /// 1990..=2245.
    pub manufactured_year: u16,
    pub edid_version: u8,
    pub edid_revision: u8,
    /// Byte 20 bit 7 is always set (digital input).
    pub video_bit_depth: BitDepth,
    pub video_interface: InterfaceType,
    /// Centimetres.
    pub horizontal_screen_size: u8,
    pub vertical_screen_size: u8,
    pub dpms_standby: bool,
    pub dpms_suspend: bool,
    pub dpms_active_off: bool,
    pub ycrcb422: bool,
    pub ycrcb444: bool,
    /// Established timings, bytes 35-37 as one little-endian 24-bit value
    /// (bit 5: 640x480@60, bit 0: 800x600@60, bit 11: 1024x768@60; see the
    /// `TIMING_*` constants).
    pub established_timings: u32,
    pub standard_timings: [StandardTiming; 8],
    pub preferred_timing: TimingDescriptor,
    pub descriptor2: MonitorDescriptor,
    pub descriptor3: MonitorDescriptor,
    pub descriptor4: MonitorDescriptor,
    pub extension_count: u8,
}

impl Edid {
    pub const TIMING_640X480_60: u32 = 1 << 5;
    pub const TIMING_800X600_60: u32 = 1;
    pub const TIMING_1024X768_60: u32 = 1 << 11;

    /// The EDID UsbKVM presents: a valid PNP
    /// manufacturer and product (with 0 Windows' DisplayLink driver ignores
    /// the EDID and falls back to 1280x1024 only), 1920x1080 preferred.
    pub fn usbkvm() -> Self {
        Edid {
            manufacturer_id: 0xD041,
            manufacturer_product: 0x0001,
            manufactured_week: 1,
            manufactured_year: 2026,
            video_interface: InterfaceType::DisplayPort,
            horizontal_screen_size: 32,
            vertical_screen_size: 18,
            established_timings: Self::TIMING_640X480_60 | Self::TIMING_800X600_60 | Self::TIMING_1024X768_60,
            standard_timings: [
                StandardTiming::new(1024, AspectRatio::Aspect16x9, 60),
                StandardTiming::new(1280, AspectRatio::Aspect16x9, 60),
                StandardTiming::new(1600, AspectRatio::Aspect16x9, 60),
                StandardTiming::new(1920, AspectRatio::Aspect16x9, 60),
                StandardTiming::UNUSED,
                StandardTiming::UNUSED,
                StandardTiming::UNUSED,
                StandardTiming::UNUSED,
            ],
            preferred_timing: TimingDescriptor {
                pixel_clock: 13850,
                horizontal_active_pixels: 1920,
                horizontal_blanking_pixels: 160,
                horizontal_front_porch: 48,
                horizontal_sync_pulse_pixels: 32,
                horizontal_image_size: 477,
                horizontal_border_pixels: 0,
                vertical_active_lines: 1080,
                vertical_blanking_lines: 31,
                vertical_front_porch: 3,
                vertical_sync_pulse_lines: 5,
                vertical_image_size: 268,
                vertical_border_lines: 0,
                interlaced: false,
                digital_sync: true,
            },
            descriptor2: MonitorDescriptor::with_text(MonitorDescriptor::MONITOR_NAME, "UsbKVM"),
            ..Edid::default()
        }
    }

    /// The 128 bytes, checksum included.
    pub fn bytes(&self) -> [u8; EDID_LEN] {
        assert!((1990..=2245).contains(&self.manufactured_year), "year {}", self.manufactured_year);
        let mut b = [0u8; EDID_LEN];
        b[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        b[8..10].copy_from_slice(&self.manufacturer_id.to_le_bytes());
        b[10..12].copy_from_slice(&self.manufacturer_product.to_le_bytes());
        b[12..16].copy_from_slice(&self.serial_number.to_le_bytes());
        b[16] = self.manufactured_week;
        b[17] = (self.manufactured_year - 1990) as u8;
        b[18] = self.edid_version;
        b[19] = self.edid_revision;
        b[20] = 0x80 | ((self.video_bit_depth as u8) << 4) | self.video_interface as u8;
        b[21] = self.horizontal_screen_size;
        b[22] = self.vertical_screen_size;
        b[24] = (self.dpms_standby as u8) << 7
            | (self.dpms_suspend as u8) << 6
            | (self.dpms_active_off as u8) << 5
            | (self.ycrcb422 as u8) << 4
            | (self.ycrcb444 as u8) << 3;
        b[35..38].copy_from_slice(&self.established_timings.to_le_bytes()[..3]);
        for (i, t) in self.standard_timings.iter().enumerate() {
            b[38 + i * 2..40 + i * 2].copy_from_slice(&t.bytes());
        }
        b[54..72].copy_from_slice(&self.preferred_timing.bytes());
        b[72..90].copy_from_slice(&self.descriptor2.bytes());
        b[90..108].copy_from_slice(&self.descriptor3.bytes());
        b[108..126].copy_from_slice(&self.descriptor4.bytes());
        b[126] = self.extension_count;
        b[127] = checksum(&b);
        b
    }
}

impl Default for Edid {
    /// EDID 1.3, digital input, unused
    /// standard timings, dummy descriptors.
    fn default() -> Self {
        Edid {
            manufacturer_id: 0,
            manufacturer_product: 0,
            serial_number: 0,
            manufactured_week: 0,
            manufactured_year: 1990,
            edid_version: 1,
            edid_revision: 3,
            video_bit_depth: BitDepth::Undefined,
            video_interface: InterfaceType::Undefined,
            horizontal_screen_size: 0,
            vertical_screen_size: 0,
            dpms_standby: false,
            dpms_suspend: false,
            dpms_active_off: false,
            ycrcb422: false,
            ycrcb444: false,
            established_timings: 0,
            standard_timings: [StandardTiming::UNUSED; 8],
            preferred_timing: TimingDescriptor::default(),
            descriptor2: MonitorDescriptor::dummy(),
            descriptor3: MonitorDescriptor::dummy(),
            descriptor4: MonitorDescriptor::dummy(),
            extension_count: 0,
        }
    }
}

/// The byte that makes the 128 bytes sum to 0 mod 256 (over bytes 0..127).
pub fn checksum(edid: &[u8; EDID_LEN]) -> u8 {
    let sum: u32 = edid[..EDID_LEN - 1].iter().map(|&b| b as u32).sum();
    (256 - sum % 256) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes of UsbKVM's EDID ([`Edid::usbkvm`]), worked out by hand from
    /// the field layout.
    #[test]
    fn usbkvm_edid_bytes() {
        let b = Edid::usbkvm().bytes();
        assert_eq!(&b[0..8], &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        assert_eq!(&b[8..12], &[0x41, 0xd0, 0x01, 0x00]); // "PNP", product 1
        assert_eq!(&b[16..21], &[1, 36, 1, 3, 0x85]);
        assert_eq!(&b[21..23], &[32, 18]);
        assert_eq!(&b[35..38], &[0b0010_0001, 0b0000_1000, 0]);
        assert_eq!(&b[38..46], &[97, 0xc0, 129, 0xc0, 169, 0xc0, 209, 0xc0]);
        assert_eq!(&b[46..54], &[1, 1, 1, 1, 1, 1, 1, 1]);
        // 138.50 MHz 1920x1080, CVT reduced blanking.
        assert_eq!(&b[54..72], &[0x1a, 0x36, 0x80, 0xa0, 0x70, 0x38, 0x1f, 0x40, 0x30, 0x20, 0x35, 0x00, 0xdd, 0x0c, 0x11, 0x00, 0x00, 0x18]);
        assert_eq!(b[71] & 0b0001_1000, 0b0001_1000); // digital separate sync, bits 59 and 60
        assert_eq!(&b[72..77], &[0, 0, 0, 0xfc, 0]);
        assert_eq!(&b[77..90], b"UsbKVM\0\0\0\0\0\0\0");
        assert_eq!(&b[90..95], &[0, 0, 0, 0x10, 0]);
        assert_eq!(&b[108..113], &[0, 0, 0, 0x10, 0]);
        assert_eq!(b[126], 0);
        assert_eq!(b.iter().map(|&x| x as u32).sum::<u32>() % 256, 0);
    }
}
