//! libjpeg-turbo through its TurboJPEG API, linked statically.

use std::ffi::{CStr, c_char, c_int, c_uchar, c_ulong, c_void};
use std::io;
use std::ptr::NonNull;

/// Chrominance subsampling (TurboJPEG `TJSAMP_*` values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum Subsampling {
    S444 = 0,
    S422 = 1,
    S420 = 2,
    Gray = 3,
    S440 = 4,
}

impl Subsampling {
    /// The name the web UI and the query string use ("420", "Gray", ...).
    pub fn name(self) -> &'static str {
        match self {
            Subsampling::S444 => "444",
            Subsampling::S422 => "422",
            Subsampling::S420 => "420",
            Subsampling::Gray => "Gray",
            Subsampling::S440 => "440",
        }
    }

    /// Parses the query string value: 420, 422, 440, 444, gray/Gray/GRAY.
    pub fn parse(value: &str) -> Option<Subsampling> {
        Some(match value {
            "420" => Subsampling::S420,
            "422" => Subsampling::S422,
            "440" => Subsampling::S440,
            "444" => Subsampling::S444,
            "gray" | "Gray" | "GRAY" => Subsampling::Gray,
            _ => return None,
        })
    }

    fn from_raw(value: c_int) -> Option<Subsampling> {
        Some(match value {
            0 => Subsampling::S444,
            1 => Subsampling::S422,
            2 => Subsampling::S420,
            3 => Subsampling::Gray,
            4 => Subsampling::S440,
            _ => return None,
        })
    }
}

// TurboJPEG constants.
const TJPF_RGBX: c_int = 2;
const TJFLAG_NOREALLOC: c_int = 1024;
const TJFLAG_FASTDCT: c_int = 2048;

type TjHandle = *mut c_void;

unsafe extern "C" {
    fn tjInitCompress() -> TjHandle;
    fn tjInitDecompress() -> TjHandle;
    fn tjDestroy(handle: TjHandle) -> c_int;
    fn tjBufSize(width: c_int, height: c_int, jpeg_subsamp: c_int) -> c_ulong;
    fn tjGetErrorStr2(handle: TjHandle) -> *mut c_char;
    fn tjCompress2(
        handle: TjHandle,
        src_buf: *const c_uchar,
        width: c_int,
        pitch: c_int,
        height: c_int,
        pixel_format: c_int,
        jpeg_buf: *mut *mut c_uchar,
        jpeg_size: *mut c_ulong,
        jpeg_subsamp: c_int,
        jpeg_qual: c_int,
        flags: c_int,
    ) -> c_int;
    fn tjCompressFromYUVPlanes(
        handle: TjHandle,
        src_planes: *mut *const c_uchar,
        width: c_int,
        strides: *const c_int,
        height: c_int,
        subsamp: c_int,
        jpeg_buf: *mut *mut c_uchar,
        jpeg_size: *mut c_ulong,
        jpeg_qual: c_int,
        flags: c_int,
    ) -> c_int;
    fn tjDecompressHeader3(
        handle: TjHandle,
        jpeg_buf: *const c_uchar,
        jpeg_size: c_ulong,
        width: *mut c_int,
        height: *mut c_int,
        jpeg_subsamp: *mut c_int,
        jpeg_colorspace: *mut c_int,
    ) -> c_int;
    fn tjDecompress2(
        handle: TjHandle,
        jpeg_buf: *const c_uchar,
        jpeg_size: c_ulong,
        dst_buf: *mut c_uchar,
        width: c_int,
        pitch: c_int,
        height: c_int,
        pixel_format: c_int,
        flags: c_int,
    ) -> c_int;
}

struct Handle(NonNull<c_void>);

// A TurboJPEG handle is not tied to a thread; it is used by one thread at a time.
unsafe impl Send for Handle {}

impl Handle {
    fn new(raw: TjHandle, what: &str) -> io::Result<Handle> {
        NonNull::new(raw).map(Handle).ok_or_else(|| io::Error::other(format!("{what} failed")))
    }

    fn error(&self, what: &str) -> io::Error {
        // SAFETY: the handle is valid; the message is a static or handle-owned C string.
        let message = unsafe {
            let p = tjGetErrorStr2(self.0.as_ptr());
            if p.is_null() { "unknown error".into() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        io::Error::other(format!("{what}: {message}"))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: created by tjInit*, destroyed once.
        unsafe { tjDestroy(self.0.as_ptr()) };
    }
}

fn to_int(value: usize, what: &str) -> io::Result<c_int> {
    c_int::try_from(value).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("{what} too large")))
}

/// Largest JPEG TurboJPEG can produce for the size and subsampling.
pub fn buf_size(width: usize, height: usize, subsampling: Subsampling) -> usize {
    // SAFETY: pure function.
    unsafe { tjBufSize(width.min(c_int::MAX as usize) as c_int, height.min(c_int::MAX as usize) as c_int, subsampling as c_int) as usize }
}

/// JPEG compressor (fast DCT, output into the caller's buffer).
pub struct Compressor {
    handle: Handle,
    pub subsampling: Subsampling,
    pub quality: i32,
}

impl Compressor {
    pub fn new(quality: i32, subsampling: Subsampling) -> io::Result<Compressor> {
        // SAFETY: plain constructor.
        let handle = Handle::new(unsafe { tjInitCompress() }, "tjInitCompress")?;
        Ok(Compressor { handle, subsampling, quality })
    }

    /// Largest output for a width x height image with this compressor's subsampling.
    pub fn max_len(&self, width: usize, height: usize) -> usize {
        buf_size(width, height, self.subsampling)
    }

    /// Compresses RGBX pixels (`pitch` bytes per line) and appends the JPEG to `out`.
    /// Returns its length. `quality` overrides the compressor's.
    pub fn compress_rgbx(&mut self, rgbx: &[u8], width: usize, pitch: usize, height: usize, out: &mut Vec<u8>, quality: Option<i32>) -> io::Result<usize> {
        if width == 0 || height == 0 || pitch < width * 4 || rgbx.len() < (height - 1) * pitch + width * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad RGBX image geometry"));
        }

        let (w, p, h) = (to_int(width, "width")?, to_int(pitch, "pitch")?, to_int(height, "height")?);
        let quality = quality.unwrap_or(self.quality);
        self.write_into(out, width, height, |handle, buf, size| unsafe {
            // SAFETY: the source is checked above; `buf` has tjBufSize bytes of room.
            tjCompress2(handle, rgbx.as_ptr(), w, p, h, TJPF_RGBX, buf, size, self.subsampling as c_int, quality, TJFLAG_FASTDCT | TJFLAG_NOREALLOC)
        })
    }

    /// Compresses planar YCbCr (JFIF, full range) laid out as
    /// [`PlaneSizes`](crate::yuv::PlaneSizes) describes for this compressor's subsampling,
    /// skipping libjpeg-turbo's colour conversion. Appends the JPEG to `out`.
    #[allow(clippy::too_many_arguments)]
    pub fn compress_yuv_planes(
        &mut self,
        y: &[u8],
        y_stride: usize,
        cb: &[u8],
        cr: &[u8],
        chroma_stride: usize,
        width: usize,
        height: usize,
        out: &mut Vec<u8>,
        quality: Option<i32>,
    ) -> io::Result<usize> {
        let sizes = crate::yuv::PlaneSizes::new(width.max(1), height.max(1), self.subsampling);
        let chroma_needed = if sizes.chroma_height > 0 { (sizes.chroma_height - 1) * chroma_stride + sizes.chroma_width } else { 0 };
        if width == 0
            || height == 0
            || y_stride < sizes.luma_width
            || y.len() < (sizes.luma_height - 1) * y_stride + sizes.luma_width
            || (sizes.chroma_height > 0 && (chroma_stride < sizes.chroma_width || cb.len() < chroma_needed || cr.len() < chroma_needed))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad YUV plane geometry"));
        }

        let (w, h) = (to_int(width, "width")?, to_int(height, "height")?);
        let strides = [to_int(y_stride, "stride")?, to_int(chroma_stride, "stride")?, to_int(chroma_stride, "stride")?];
        let mut planes = [y.as_ptr(), cb.as_ptr(), cr.as_ptr()];
        let quality = quality.unwrap_or(self.quality);
        let subsampling = self.subsampling as c_int;
        self.write_into(out, width, height, |handle, buf, size| unsafe {
            // SAFETY: the planes are checked above; `buf` has tjBufSize bytes of room.
            tjCompressFromYUVPlanes(handle, planes.as_mut_ptr(), w, strides.as_ptr(), h, subsampling, buf, size, quality, TJFLAG_FASTDCT | TJFLAG_NOREALLOC)
        })
    }

    fn write_into(
        &self,
        out: &mut Vec<u8>,
        width: usize,
        height: usize,
        compress: impl FnOnce(TjHandle, *mut *mut c_uchar, *mut c_ulong) -> c_int,
    ) -> io::Result<usize> {
        // With TJFLAG_NOREALLOC TurboJPEG assumes tjBufSize bytes of room.
        let room = self.max_len(width, height);
        out.reserve(room);
        let start = out.len();
        // SAFETY: `room` bytes of spare capacity were reserved above; TurboJPEG writes
        // `size` bytes there, and only those become part of the vector.
        unsafe {
            let mut buf = out.as_mut_ptr().add(start);
            let mut size = room as c_ulong;
            let result = compress(self.handle.0.as_ptr(), &mut buf, &mut size);
            if result != 0 {
                return Err(self.handle.error("JPEG compress"));
            }
            if buf != out.as_mut_ptr().add(start) || size as usize > room {
                return Err(io::Error::other("JPEG compress overflowed its buffer"));
            }
            out.set_len(start + size as usize);
            Ok(size as usize)
        }
    }
}

/// JPEG header fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JpegInfo {
    pub width: usize,
    pub height: usize,
    /// None for subsamplings this crate does not produce (4:1:1, 4:4:1).
    pub subsampling: Option<Subsampling>,
}

/// JPEG decompressor, used to check what viewers would show.
pub struct Decompressor {
    handle: Handle,
}

impl Decompressor {
    pub fn new() -> io::Result<Decompressor> {
        // SAFETY: plain constructor.
        Ok(Decompressor { handle: Handle::new(unsafe { tjInitDecompress() }, "tjInitDecompress")? })
    }

    pub fn header(&mut self, jpeg: &[u8]) -> io::Result<JpegInfo> {
        let (mut w, mut h, mut s, mut c) = (0, 0, 0, 0);
        // SAFETY: valid buffer and out pointers.
        let result = unsafe { tjDecompressHeader3(self.handle.0.as_ptr(), jpeg.as_ptr(), jpeg.len() as c_ulong, &mut w, &mut h, &mut s, &mut c) };
        if result != 0 {
            return Err(self.handle.error("JPEG header"));
        }
        Ok(JpegInfo { width: w as usize, height: h as usize, subsampling: Subsampling::from_raw(s) })
    }

    /// Decompresses to RGBX (`pitch` bytes per line).
    pub fn decompress_rgbx(&mut self, jpeg: &[u8], out: &mut [u8], width: usize, pitch: usize, height: usize) -> io::Result<()> {
        if width == 0 || height == 0 || pitch < width * 4 || out.len() < (height - 1) * pitch + width * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "output too small"));
        }
        // SAFETY: the output size is checked above.
        let result = unsafe {
            tjDecompress2(
                self.handle.0.as_ptr(),
                jpeg.as_ptr(),
                jpeg.len() as c_ulong,
                out.as_mut_ptr(),
                to_int(width, "width")?,
                to_int(pitch, "pitch")?,
                to_int(height, "height")?,
                TJPF_RGBX,
                0,
            )
        };
        if result != 0 {
            return Err(self.handle.error("JPEG decompress"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_and_decompress_rgbx() {
        let (w, h) = (100, 60);
        let mut rgbx = vec![0u8; w * h * 4];
        for (i, px) in rgbx.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            px.copy_from_slice(&[(x * 2) as u8, (y * 4) as u8, 128, 0]);
        }
        let mut c = Compressor::new(90, Subsampling::S444).unwrap();
        let mut out = vec![1, 2, 3];
        let n = c.compress_rgbx(&rgbx, w, w * 4, h, &mut out, None).unwrap();
        assert_eq!(out.len(), 3 + n);
        assert_eq!(&out[..3], &[1, 2, 3]);
        let jpeg = &out[3..];
        assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
        assert_eq!(&jpeg[n - 2..], &[0xff, 0xd9]);

        let mut d = Decompressor::new().unwrap();
        let info = d.header(jpeg).unwrap();
        assert_eq!(info, JpegInfo { width: w, height: h, subsampling: Some(Subsampling::S444) });
        let mut back = vec![0u8; w * h * 4];
        d.decompress_rgbx(jpeg, &mut back, w, w * 4, h).unwrap();
        let err: f64 = rgbx
            .as_chunks::<4>()
            .0
            .iter()
            .zip(back.as_chunks::<4>().0)
            .map(|(a, b)| (0..3).map(|k| (a[k] as f64 - b[k] as f64).abs()).sum::<f64>())
            .sum::<f64>()
            / (w * h * 3) as f64;
        assert!(err < 2.0, "mean error {err}");
        assert!(d.header(&[0u8; 64]).is_err());
    }

    #[test]
    fn subsampling_names() {
        for s in [Subsampling::S420, Subsampling::S422, Subsampling::S440, Subsampling::S444, Subsampling::Gray] {
            assert_eq!(Subsampling::parse(s.name()), Some(s));
        }
        assert_eq!(Subsampling::parse("gray"), Some(Subsampling::Gray));
        assert_eq!(Subsampling::parse("GRAY"), Some(Subsampling::Gray));
        assert_eq!(Subsampling::parse("gRay"), None);
        assert_eq!(Subsampling::parse("411"), None);
        assert_eq!(Subsampling::Gray.name(), "Gray");
    }
}
