//! Image encoders for the viewers and their settings.

use crate::jpeg::{Compressor, Subsampling, buf_size};
use crate::yuv::{self, PlaneSizes};
use std::io;

/// Compresses screen images. The input is always RGB565 (little-endian), the frame
/// store's own format. One instance is used by one thread at a time.
pub trait FrameEncoder: Send {
    /// MIME type of one encoded image, such as image/jpeg.
    fn content_type(&self) -> &'static str;

    /// Upper bound of one encoded image.
    fn max_encoded_len(&self, width: usize, height: usize) -> usize;

    /// Encodes width x height pixels, `stride` pixels apart, appending the image to
    /// `out`; returns its length.
    fn encode(&mut self, pixels: &[u16], width: usize, height: usize, stride: usize, out: &mut Vec<u8>) -> io::Result<usize>;
}

/// What the JPEG encoder is fed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JpegInput {
    /// RGB565 converted to YCbCr planes here, compressed with tjCompressFromYUVPlanes.
    Yuv,
    /// RGB565 converted to RGBX, compressed with tjCompress2.
    Rgbx,
}

impl JpegInput {
    /// Parses the query string value: yuv or rgbx (any case).
    pub fn parse(value: &str) -> Option<JpegInput> {
        if value.eq_ignore_ascii_case("yuv") {
            Some(JpegInput::Yuv)
        } else if value.eq_ignore_ascii_case("rgbx") {
            Some(JpegInput::Rgbx)
        } else {
            None
        }
    }
}

/// What a stream is encoded with. Viewers asking for equal settings share one encoder,
/// so this is also the key of the shared encode groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EncoderSettings {
    /// 1 to 100.
    pub quality: u8,
    pub subsampling: Subsampling,
    pub input: JpegInput,
}

impl Default for EncoderSettings {
    /// Quality 80, 4:2:0, from YUV planes.
    fn default() -> Self {
        EncoderSettings { quality: 80, subsampling: Subsampling::S420, input: JpegInput::Yuv }
    }
}

impl EncoderSettings {
    /// The settings the encoder really uses: YUV planes only cover some subsamplings.
    pub fn normalize(self) -> EncoderSettings {
        match self.input {
            JpegInput::Yuv if !yuv::supports(self.subsampling) => EncoderSettings { input: JpegInput::Rgbx, ..self },
            _ => self,
        }
    }

    pub fn create_encoder(self) -> io::Result<Box<dyn FrameEncoder>> {
        Ok(Box::new(JpegFrameEncoder::new(self)?))
    }
}

// Small rectangles (a typed character, the cursor) are cheap: encode them well enough that
// text does not smear, with full chroma resolution, since coloured strokes are a pixel or
// two wide.
const SMALL_IMAGE_PIXELS: usize = 4096;
const SMALL_IMAGE_QUALITY: i32 = 95;

/// libjpeg-turbo encoder for RGB565 images, through YCbCr planes or RGBX.
pub struct JpegFrameEncoder {
    compressor: Compressor,
    settings: EncoderSettings,
    scratch: Vec<u8>,
}

impl JpegFrameEncoder {
    pub fn new(settings: EncoderSettings) -> io::Result<JpegFrameEncoder> {
        let settings = settings.normalize();
        Ok(JpegFrameEncoder { compressor: Compressor::new(settings.quality.into(), settings.subsampling)?, settings, scratch: Vec::new() })
    }

    // Quality and subsampling of a width x height image.
    fn image_settings(&self, width: usize, height: usize) -> (i32, Subsampling) {
        let EncoderSettings { quality, subsampling, .. } = self.settings;
        if width * height > SMALL_IMAGE_PIXELS {
            (quality.into(), subsampling)
        } else {
            (SMALL_IMAGE_QUALITY.max(quality.into()), if subsampling == Subsampling::Gray { subsampling } else { Subsampling::S444 })
        }
    }
}

impl FrameEncoder for JpegFrameEncoder {
    fn content_type(&self) -> &'static str {
        "image/jpeg"
    }

    fn max_encoded_len(&self, width: usize, height: usize) -> usize {
        buf_size(width, height, self.image_settings(width, height).1)
    }

    fn encode(&mut self, pixels: &[u16], width: usize, height: usize, stride: usize, out: &mut Vec<u8>) -> io::Result<usize> {
        if width == 0 || height == 0 || stride < width || pixels.len() < (height - 1) * stride + width {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad image geometry"));
        }
        let (quality, subsampling) = self.image_settings(width, height);
        self.compressor.subsampling = subsampling;

        if self.settings.input == JpegInput::Yuv {
            let sizes = PlaneSizes::new(width, height, subsampling);
            let (luma, chroma) = (sizes.luma_len(), sizes.chroma_len());
            let mut scratch = std::mem::take(&mut self.scratch);
            if scratch.len() < luma + 2 * chroma {
                scratch = vec![0; luma + 2 * chroma];
            }
            let (y, rest) = scratch.split_at_mut(luma);
            let (cb, rest) = rest.split_at_mut(chroma);
            let cr = &mut rest[..chroma];
            yuv::convert(pixels, width, height, stride, subsampling, y, sizes.luma_width, cb, cr, sizes.chroma_width);
            let result = self.compressor.compress_yuv_planes(y, sizes.luma_width, cb, cr, sizes.chroma_width, width, height, out, Some(quality));
            self.scratch = scratch;
            result
        } else {
            let pitch = width * 4;
            let mut scratch = std::mem::take(&mut self.scratch);
            if scratch.len() < pitch * height {
                scratch = vec![0; pitch * height];
            }
            for row in 0..height {
                yuv::rgb565_row_to_rgbx(&pixels[row * stride..][..width], &mut scratch[row * pitch..]);
            }
            let result = self.compressor.compress_rgbx(&scratch[..pitch * height], width, pitch, height, out, Some(quality));
            self.scratch = scratch;
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jpeg::Decompressor;

    pub(crate) fn gradient(width: usize, height: usize) -> Vec<u16> {
        let mut px = vec![0u16; width * height];
        for y in 0..height {
            for x in 0..width {
                let r = (x * 31 / width.max(2).saturating_sub(1).max(1)) as u16;
                let g = (y * 63 / height.max(2).saturating_sub(1).max(1)) as u16;
                let b = ((x + y) * 31 / (width + height)) as u16;
                px[y * width + x] = (r << 11) | (g << 5) | b;
            }
        }
        px
    }

    fn psnr(pixels: &[u16], width: usize, height: usize, jpeg: &[u8]) -> f64 {
        let mut d = Decompressor::new().unwrap();
        let info = d.header(jpeg).unwrap();
        assert_eq!((info.width, info.height), (width, height));
        let mut rgbx = vec![0u8; width * height * 4];
        d.decompress_rgbx(jpeg, &mut rgbx, width, width * 4, height).unwrap();
        let mut sum = 0.0;
        for (p, q) in pixels.iter().zip(rgbx.as_chunks::<4>().0) {
            let e = yuv::rgb565_to_rgbx(*p);
            for k in 0..3 {
                let diff = e[k] as f64 - q[k] as f64;
                sum += diff * diff;
            }
        }
        let mse = sum / (width * height * 3) as f64;
        10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10()
    }

    #[test]
    fn settings_normalize_and_parse() {
        let s = EncoderSettings::default();
        assert_eq!(s, EncoderSettings { quality: 80, subsampling: Subsampling::S420, input: JpegInput::Yuv });
        let s440 = EncoderSettings { subsampling: Subsampling::S440, ..s };
        assert_eq!(s440.normalize().input, JpegInput::Rgbx);
        assert_eq!(JpegInput::parse("YUV"), Some(JpegInput::Yuv));
        assert_eq!(JpegInput::parse("hw"), None);
        assert_eq!(JpegInput::parse("Rgbx"), Some(JpegInput::Rgbx));
        assert_eq!(JpegInput::parse("png"), None);
    }

    // The YUV path decodes to the same picture as libjpeg-turbo's own RGB path.
    #[test]
    fn yuv_and_rgbx_paths_agree() {
        for &(w, h, stride) in &[(320, 200, 320), (101, 77, 128), (31, 9, 31)] {
            let packed = gradient(w, h);
            let mut px = vec![0x1234u16; stride * h];
            for y in 0..h {
                px[y * stride..y * stride + w].copy_from_slice(&packed[y * w..(y + 1) * w]);
            }
            for sub in [Subsampling::S420, Subsampling::S422, Subsampling::S444, Subsampling::Gray] {
                let mut results = Vec::new();
                for input in [JpegInput::Yuv, JpegInput::Rgbx] {
                    let mut e = JpegFrameEncoder::new(EncoderSettings { quality: 90, subsampling: sub, input }).unwrap();
                    let mut out = Vec::new();
                    let n = e.encode(&px, w, h, stride, &mut out).unwrap();
                    assert_eq!(n, out.len());
                    assert!(n <= e.max_encoded_len(w, h));
                    results.push(out);
                }
                if sub != Subsampling::Gray {
                    let (a, b) = (psnr(&packed, w, h, &results[0]), psnr(&packed, w, h, &results[1]));
                    assert!(a > 30.0 && (a - b).abs() < 1.5, "{sub:?} {w}x{h}: yuv {a:.1} dB, rgbx {b:.1} dB");
                }
            }
        }
    }

    #[test]
    fn small_images_use_a_high_quality() {
        let px = gradient(64, 64);
        let mut e = JpegFrameEncoder::new(EncoderSettings { quality: 10, ..EncoderSettings::default() }).unwrap();
        let mut small = Vec::new();
        e.encode(&px, 64, 64, 64, &mut small).unwrap();
        let mut large = Vec::new();
        let big = gradient(65, 64);
        e.encode(&big, 65, 64, 65, &mut large).unwrap();
        // 64x64 = 4096 pixels is at the small image quality; 65x64 at quality 10.
        assert!(psnr(&px, 64, 64, &small) > psnr(&big, 65, 64, &large) + 5.0);
    }

    // Small images keep the colour of thin strokes, whatever the stream's subsampling.
    #[test]
    fn small_images_keep_coloured_text() {
        // Three-pixel dark red checks on white.
        let px: Vec<u16> = (0..64 * 64).map(|i| if (i % 64 / 3 + i / 64 / 3) % 3 == 0 { 0xc000 } else { 0xffff }).collect();
        for subsampling in [Subsampling::S420, Subsampling::S422, Subsampling::S440] {
            let mut e = JpegFrameEncoder::new(EncoderSettings { subsampling, ..EncoderSettings::default() }).unwrap();
            let mut out = Vec::new();
            let length = e.encode(&px, 64, 64, 64, &mut out).unwrap();
            assert!(length <= e.max_encoded_len(64, 64));
            let db = psnr(&px, 64, 64, &out);
            assert!(db > 34.0, "{subsampling:?}: {db:.1} dB, {length} bytes");
        }

        // Except in a gray stream: they would be the only colour in it.
        let mut e = JpegFrameEncoder::new(EncoderSettings { subsampling: Subsampling::Gray, ..EncoderSettings::default() }).unwrap();
        let mut out = Vec::new();
        e.encode(&px, 64, 64, 64, &mut out).unwrap();
        assert_eq!(Decompressor::new().unwrap().header(&out).unwrap().subsampling, Some(Subsampling::Gray));
    }
}
