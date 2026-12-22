//! Hardware H.264 encoder over V4L2 memory-to-memory (bcm2835-codec, /dev/video11 on the
//! Raspberry Pi).
//!
//! The V4L2 structs and ioctl numbers are declared here (`sys`) for 64-bit Linux, with
//! tests that pin their sizes, offsets and numbers to the kernel's `linux/videodev2.h`.
//! It handles the bcm2835 firmware's quirks: header-only capture buffers are joined with
//! the next slice, input buffers are reclaimed with POLLOUT, and the streams are rebuilt
//! after a timeout or a stream error.
//!
//! Input is RGB565 little-endian with any line stride, which the firmware converts to
//! limited-range BT.601, copied by [`V4l2Encoder::encode`] or written by the caller straight
//! into the driver buffer ([`V4l2Encoder::begin_frame`]). One frame in flight: each encode
//! blocks until the frame is encoded or a 1 s timeout. A size change rebuilds the driver
//! buffers (the next frame is then an IDR). Off Linux every call fails with `ENODEV`.

use std::io;

pub const DEFAULT_DEVICE: &str = "/dev/video11";

/// How to open the encoder.
#[derive(Clone, Debug)]
pub struct V4l2Options {
    /// Initial size; 0 sets the driver buffers up on the first frame.
    pub width: usize,
    pub height: usize,
    /// Bit/s of the rate control (VBR); 0 means 4 Mbit/s.
    pub bitrate: u32,
    /// Frames per second of the budget; 0 keeps the driver default (30).
    pub fps: u32,
    /// Frames between IDRs, 0 = only the first.
    pub idr_period: u32,
    pub device: String,
}

impl Default for V4l2Options {
    fn default() -> Self {
        V4l2Options { width: 0, height: 0, bitrate: 0, fps: 0, idr_period: 60, device: DEFAULT_DEVICE.into() }
    }
}

/// Driver buffer layout returned by [`V4l2Encoder::begin_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLayout {
    /// Bytes per line.
    pub stride: usize,
    /// Lines.
    pub rows: usize,
}

const MIN_SIZE: usize = 32;
const MAX_SIZE: usize = 4096;

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_owned())
}

/// The V4L2 ABI of 64-bit Linux (`linux/videodev2.h`), as far as the encoder needs it.
#[allow(dead_code)]
mod sys {
    pub const BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
    pub const BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;
    pub const MEMORY_MMAP: u32 = 1;
    pub const FIELD_NONE: u32 = 1;
    pub const CAP_VIDEO_M2M_MPLANE: u32 = 0x4000;
    pub const CAP_STREAMING: u32 = 0x0400_0000;
    pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
    pub const BUF_FLAG_KEYFRAME: u32 = 0x8;
    pub const BUF_FLAG_ERROR: u32 = 0x40;

    const fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_le_bytes(*code)
    }
    pub const PIX_FMT_RGB565: u32 = fourcc(b"RGBP");
    pub const PIX_FMT_H264: u32 = fourcc(b"H264");

    const CID_CODEC_BASE: u32 = 0x0099_0900;
    pub const CID_B_FRAMES: u32 = CID_CODEC_BASE + 202;
    pub const CID_BITRATE_MODE: u32 = CID_CODEC_BASE + 206;
    pub const CID_BITRATE: u32 = CID_CODEC_BASE + 207;
    pub const CID_REPEAT_SEQ_HEADER: u32 = CID_CODEC_BASE + 226;
    pub const CID_FORCE_KEY_FRAME: u32 = CID_CODEC_BASE + 229;
    pub const CID_H264_I_PERIOD: u32 = CID_CODEC_BASE + 358;
    pub const CID_H264_PROFILE: u32 = CID_CODEC_BASE + 363;
    pub const BITRATE_MODE_VBR: i32 = 0;
    pub const H264_PROFILE_BASELINE: i32 = 0;
    pub const H264_PROFILE_CONSTRAINED_BASELINE: i32 = 1;

    /// `_IOC(dir, 'V', nr, size)`; dir 1 = write, 2 = read, 3 = both.
    const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
        (dir << 30) | ((size as u32) << 16) | ((b'V' as u32) << 8) | nr
    }
    pub const QUERYCAP: u32 = ioc(2, 0, size_of::<Capability>());
    pub const ENUM_FMT: u32 = ioc(3, 2, size_of::<FmtDesc>());
    pub const S_FMT: u32 = ioc(3, 5, size_of::<Format>());
    pub const REQBUFS: u32 = ioc(3, 8, size_of::<RequestBuffers>());
    pub const QUERYBUF: u32 = ioc(3, 9, size_of::<Buffer>());
    pub const QBUF: u32 = ioc(3, 15, size_of::<Buffer>());
    pub const DQBUF: u32 = ioc(3, 17, size_of::<Buffer>());
    pub const STREAMON: u32 = ioc(1, 18, size_of::<i32>());
    pub const STREAMOFF: u32 = ioc(1, 19, size_of::<i32>());
    pub const S_PARM: u32 = ioc(3, 22, size_of::<StreamParm>());
    pub const S_CTRL: u32 = ioc(3, 28, size_of::<Control>());

    #[repr(C)]
    pub struct Capability {
        pub driver: [u8; 16],
        pub card: [u8; 32],
        pub bus_info: [u8; 32],
        pub version: u32,
        pub capabilities: u32,
        pub device_caps: u32,
        pub reserved: [u32; 3],
    }

    #[repr(C)]
    pub struct FmtDesc {
        pub index: u32,
        pub type_: u32,
        pub flags: u32,
        pub description: [u8; 32],
        pub pixelformat: u32,
        pub mbus_code: u32,
        pub reserved: [u32; 3],
    }

    #[repr(C)]
    pub struct PlanePixFormat {
        pub sizeimage: u32,
        pub bytesperline: u32,
        pub reserved: [u16; 6],
    }

    #[repr(C)]
    pub struct PixFormatMplane {
        pub width: u32,
        pub height: u32,
        pub pixelformat: u32,
        pub field: u32,
        pub colorspace: u32,
        pub plane_fmt: [PlanePixFormat; 8],
        pub num_planes: u8,
        pub flags: u8,
        pub ycbcr_enc: u8,
        pub quantization: u8,
        pub xfer_func: u8,
        pub reserved: [u8; 7],
    }

    /// `struct v4l2_format` with its union as the multi-planar pixel format; the union is
    /// 8-aligned (it holds pointers) and 200 bytes long.
    #[repr(C, align(8))]
    pub struct Format {
        pub type_: u32,
        pub union_pad: u32,
        pub pix_mp: PixFormatMplane,
        pub union_rest: [u8; 8],
    }

    #[repr(C)]
    pub struct RequestBuffers {
        pub count: u32,
        pub type_: u32,
        pub memory: u32,
        pub capabilities: u32,
        pub flags: u8,
        pub reserved: [u8; 3],
    }

    #[repr(C)]
    pub struct Plane {
        pub bytesused: u32,
        pub length: u32,
        /// Union of `mem_offset` (the low 32 bits), `userptr` and `fd`.
        pub m: u64,
        pub data_offset: u32,
        pub reserved: [u32; 11],
    }

    #[repr(C)]
    pub struct Buffer {
        pub index: u32,
        pub type_: u32,
        pub bytesused: u32,
        pub flags: u32,
        pub field: u32,
        /// `struct timeval` (two longs), 8-aligned.
        pub timestamp: [i64; 2],
        pub timecode: [u32; 4],
        pub sequence: u32,
        pub memory: u32,
        /// Union; the planes pointer for multi-planar buffers.
        pub planes: *mut Plane,
        pub length: u32,
        pub reserved2: u32,
        pub request_fd: i32,
    }

    #[repr(C)]
    pub struct StreamParm {
        pub type_: u32,
        /// Union; for OUTPUT: capability, outputmode, timeperframe (numerator,
        /// denominator), ...
        pub parm: [u32; 50],
    }

    #[repr(C)]
    pub struct Control {
        pub id: u32,
        pub value: i32,
    }

    /// An all-zero value (the V4L2 structs are plain data: zero is valid for each).
    pub fn zeroed<T>() -> T {
        // SAFETY: only used for the repr(C) integer/array/raw-pointer structs above.
        unsafe { std::mem::zeroed() }
    }
}

/// Scans Annex B start codes up to the first coded slice (VCL NAL 1-5): whether there is one
/// and whether it is an IDR slice (NAL 5, as every slice of that picture then is). It stops
/// there because `data` is the driver's buffer, whose mapping is not cached.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn h264_scan(data: &[u8]) -> (bool, bool) {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let kind = data[i + 3] & 0x1f;
            if (1..=5).contains(&kind) {
                return (true, kind == 5);
            }
            i += 2;
        }
        i += 1;
    }
    (false, false)
}

#[cfg(target_os = "linux")]
mod device {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    use super::sys::{self, zeroed};
    use super::{V4l2Options, h264_scan, invalid};

    const MAX_OUT: usize = 2;
    const MAX_CAP: usize = 2;
    const ENCODE_TIMEOUT: Duration = Duration::from_millis(1000);

    fn ioctl<T>(file: &File, request: u32, arg: &mut T) -> io::Result<()> {
        loop {
            // SAFETY: `arg` is the struct the request number encodes (its size is in it).
            if unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg as *mut T) } >= 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn open_device(path: &str) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(path)
    }

    fn check_caps(file: &File) -> io::Result<()> {
        let mut cap: sys::Capability = zeroed();
        ioctl(file, sys::QUERYCAP, &mut cap)?;
        let caps = if cap.capabilities & sys::CAP_DEVICE_CAPS != 0 { cap.device_caps } else { cap.capabilities };
        if caps & sys::CAP_VIDEO_M2M_MPLANE == 0 || caps & sys::CAP_STREAMING == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        Ok(())
    }

    fn has_format(file: &File, type_: u32, fourcc: u32) -> bool {
        (0..64)
            .map_while(|index| {
                let mut desc: sys::FmtDesc = zeroed();
                desc.index = index;
                desc.type_ = type_;
                ioctl(file, sys::ENUM_FMT, &mut desc).ok().map(|()| desc.pixelformat)
            })
            .any(|f| f == fourcc)
    }

    /// Whether `path` is an encoder from RGB565 to H.264.
    pub fn probe(path: &str) -> bool {
        let Ok(file) = open_device(path) else { return false };
        check_caps(&file).is_ok()
            && has_format(&file, sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE, sys::PIX_FMT_RGB565)
            && has_format(&file, sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, sys::PIX_FMT_H264)
    }

    /// One mmap'd driver buffer.
    struct Mapped {
        ptr: *mut u8,
        len: usize,
        queued: bool,
    }

    /// A failed encode: `usable` when the streams survive it (a lost frame).
    struct Failure {
        error: io::Error,
        usable: bool,
    }

    impl From<io::Error> for Failure {
        fn from(error: io::Error) -> Self {
            Failure { error, usable: false }
        }
    }

    /// Where the last encoded frame is.
    pub enum Output {
        /// Header-only buffers joined with the slice, in `join`.
        Joined,
        /// In capture buffer `index`, from `offset`, `len` bytes (held until the next frame).
        Capture { index: usize, offset: usize, len: usize },
    }

    pub struct Device {
        file: File,
        bitrate: u32,
        fps: u32,
        idr_period: u32,
        /// Configured (even) size, 0 when not configured.
        width: usize,
        height: usize,
        /// The streams must be rebuilt before the next frame.
        broken: bool,
        /// Bytes per line, lines in the buffer and bytes queued per frame.
        out_stride: usize,
        out_rows: usize,
        out_used: usize,
        /// Buffer handed out by `begin`.
        out_pending: Option<usize>,
        out: Vec<Mapped>,
        cap: Vec<Mapped>,
        /// Capture buffer handed to the caller.
        held_cap: Option<usize>,
        join: Vec<u8>,
    }

    // The mmap'd pointers have no thread affinity.
    unsafe impl Send for Device {}

    impl Device {
        /// Opens the device of `options`; `bitrate` replaces the options' default.
        pub fn open(options: &V4l2Options, bitrate: u32) -> io::Result<Device> {
            let V4l2Options { width, height, fps, idr_period, .. } = *options;
            if width > super::MAX_SIZE || height > super::MAX_SIZE || fps > 1000 {
                return Err(invalid("v4l2 open: bad size or fps"));
            }
            let file = open_device(&options.device)?;
            check_caps(&file)?;
            let mut device = Device {
                file,
                bitrate,
                fps,
                idr_period,
                width: 0,
                height: 0,
                broken: false,
                out_stride: 0,
                out_rows: 0,
                out_used: 0,
                out_pending: None,
                out: Vec::new(),
                cap: Vec::new(),
                held_cap: None,
                join: Vec::new(),
            };
            // 0: configured on the first frame.
            if width > 0 && height > 0 {
                device.configure((width + 1) & !1, (height + 1) & !1)?;
            }
            Ok(device)
        }

        fn queue(&mut self, type_: u32, index: usize, bytesused: usize) -> io::Result<()> {
            let out = type_ == sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
            let length = if out { self.out[index].len } else { self.cap[index].len };
            let mut plane: sys::Plane = zeroed();
            plane.length = length as u32;
            plane.bytesused = bytesused as u32;
            let mut buffer: sys::Buffer = zeroed();
            buffer.type_ = type_;
            buffer.memory = sys::MEMORY_MMAP;
            buffer.index = index as u32;
            buffer.field = sys::FIELD_NONE;
            buffer.planes = &mut plane;
            buffer.length = 1;
            ioctl(&self.file, sys::QBUF, &mut buffer)?;
            if out { &mut self.out[index] } else { &mut self.cap[index] }.queued = true;
            Ok(())
        }

        /// Dequeues one buffer: its index, flags, data offset and bytes used. `WouldBlock`
        /// when none is ready.
        fn dequeue(&mut self, type_: u32) -> io::Result<(usize, u32, usize, usize)> {
            let mut plane: sys::Plane = zeroed();
            let mut buffer: sys::Buffer = zeroed();
            buffer.type_ = type_;
            buffer.memory = sys::MEMORY_MMAP;
            buffer.planes = &mut plane;
            buffer.length = 1;
            ioctl(&self.file, sys::DQBUF, &mut buffer)?;
            let queue = if type_ == sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE { &mut self.out } else { &mut self.cap };
            let index = buffer.index as usize;
            let mapped = queue.get_mut(index).ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
            mapped.queued = false;
            Ok((index, buffer.flags, plane.data_offset as usize, plane.bytesused as usize))
        }

        /// Dequeues every input buffer the encoder has finished with.
        fn reclaim_outputs(&mut self) -> io::Result<()> {
            loop {
                match self.dequeue(sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        }

        fn set_control(&self, id: u32, value: i32) -> io::Result<()> {
            let mut control = sys::Control { id, value };
            ioctl(&self.file, sys::S_CTRL, &mut control)
        }

        fn release_buffers(&mut self) {
            for mut type_ in [sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE, sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE] {
                let _ = ioctl(&self.file, sys::STREAMOFF, &mut type_);
            }
            let had_buffers = !self.out.is_empty() || !self.cap.is_empty();
            for mapped in self.out.drain(..).chain(self.cap.drain(..)) {
                // SAFETY: mapped by `map_queue` with this length, unmapped once.
                unsafe { libc::munmap(mapped.ptr.cast(), mapped.len) };
            }
            if had_buffers {
                for type_ in [sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE, sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE] {
                    let mut request: sys::RequestBuffers = zeroed();
                    request.memory = sys::MEMORY_MMAP;
                    request.type_ = type_;
                    let _ = ioctl(&self.file, sys::REQBUFS, &mut request);
                }
            }
            self.held_cap = None;
            self.out_pending = None;
            self.join.clear();
            self.width = 0;
            self.height = 0;
        }

        fn map_queue(&self, type_: u32, want: usize) -> io::Result<Vec<Mapped>> {
            let mut request: sys::RequestBuffers = zeroed();
            request.count = want as u32;
            request.type_ = type_;
            request.memory = sys::MEMORY_MMAP;
            ioctl(&self.file, sys::REQBUFS, &mut request)?;
            if request.count == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOMEM));
            }
            // Extra buffers the driver insists on stay unmapped and unused.
            let mut mapped: Vec<Mapped> = Vec::new();
            for index in 0..(request.count as usize).min(want) {
                let mut plane: sys::Plane = zeroed();
                let mut buffer: sys::Buffer = zeroed();
                buffer.type_ = type_;
                buffer.memory = sys::MEMORY_MMAP;
                buffer.index = index as u32;
                buffer.planes = &mut plane;
                buffer.length = 1;
                ioctl(&self.file, sys::QUERYBUF, &mut buffer)?;
                let len = plane.length as usize;
                // SAFETY: maps the driver buffer at the offset it reported.
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        self.file.as_raw_fd(),
                        (plane.m as u32) as libc::off_t,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    let error = io::Error::last_os_error();
                    for m in mapped {
                        // SAFETY: mapped just above.
                        unsafe { libc::munmap(m.ptr.cast(), m.len) };
                    }
                    return Err(error);
                }
                mapped.push(Mapped { ptr: ptr.cast(), len, queued: false });
            }
            Ok(mapped)
        }

        fn configure(&mut self, width: usize, height: usize) -> io::Result<()> {
            self.release_buffers();
            self.broken = true;
            let einval = || io::Error::from_raw_os_error(libc::EINVAL);

            let bpl = width * 2;
            let mut format: sys::Format = zeroed();
            format.type_ = sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
            format.pix_mp.width = width as u32;
            format.pix_mp.height = height as u32;
            format.pix_mp.pixelformat = sys::PIX_FMT_RGB565;
            format.pix_mp.field = sys::FIELD_NONE;
            format.pix_mp.num_planes = 1;
            format.pix_mp.plane_fmt[0].bytesperline = bpl as u32;
            format.pix_mp.plane_fmt[0].sizeimage = (bpl * height) as u32;
            ioctl(&self.file, sys::S_FMT, &mut format)?;
            // The driver may clip the size (it caps the width at 1920): refuse rather than
            // encode a cropped picture.
            let pix = &format.pix_mp;
            if pix.pixelformat != sys::PIX_FMT_RGB565
                || pix.width as usize != width
                || pix.height as usize != height
                || (pix.plane_fmt[0].bytesperline as usize) < bpl
            {
                return Err(einval());
            }
            self.out_stride = pix.plane_fmt[0].bytesperline as usize;
            let sizeimage = pix.plane_fmt[0].sizeimage as usize;
            self.out_rows = height;
            self.out_used = self.out_stride * height;
            if self.out_used > sizeimage {
                return Err(einval());
            }

            let coded = sys::PIX_FMT_H264;
            let mut format: sys::Format = zeroed();
            format.type_ = sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
            format.pix_mp.width = width as u32;
            format.pix_mp.height = height as u32;
            format.pix_mp.pixelformat = coded;
            format.pix_mp.field = sys::FIELD_NONE;
            format.pix_mp.num_planes = 1;
            // A generous hint (1 byte per pixel); the driver may pick its own.
            format.pix_mp.plane_fmt[0].sizeimage = (width * height) as u32;
            ioctl(&self.file, sys::S_FMT, &mut format)?;
            if format.pix_mp.pixelformat != coded {
                return Err(einval());
            }

            // Rate control, VBR (CBR is 4x slower here). An fps of 0 keeps the driver's 30.
            if self.fps > 0 {
                let mut parm: sys::StreamParm = zeroed();
                parm.type_ = sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
                parm.parm[2] = 1; // timeperframe.numerator
                parm.parm[3] = self.fps; // timeperframe.denominator
                ioctl(&self.file, sys::S_PARM, &mut parm)?;
            }
            self.set_control(sys::CID_BITRATE_MODE, sys::BITRATE_MODE_VBR)?;
            if self.bitrate > 0 {
                self.set_control(sys::CID_BITRATE, self.bitrate.min(i32::MAX as u32) as i32)?;
            }
            // No B-frames, SPS/PPS repeated in every IDR so a viewer can join at any keyframe.
            self.set_control(sys::CID_H264_I_PERIOD, self.idr_period.min(i32::MAX as u32) as i32)?;
            self.set_control(sys::CID_REPEAT_SEQ_HEADER, 1)?;
            // Best effort: absent or fixed on some firmware.
            let _ = self.set_control(sys::CID_B_FRAMES, 0);
            if self.set_control(sys::CID_H264_PROFILE, sys::H264_PROFILE_CONSTRAINED_BASELINE).is_err() {
                let _ = self.set_control(sys::CID_H264_PROFILE, sys::H264_PROFILE_BASELINE);
            }

            self.out = self.map_queue(sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE, MAX_OUT)?;
            // The caller writes out_used bytes into each output buffer.
            if self.out.iter().any(|m| m.len < self.out_used) {
                return Err(einval());
            }
            self.cap = self.map_queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, MAX_CAP)?;

            let mut type_ = sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE;
            ioctl(&self.file, sys::STREAMON, &mut type_)?;
            for index in 0..self.cap.len() {
                self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0)?;
            }
            let mut type_ = sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE;
            ioctl(&self.file, sys::STREAMON, &mut type_)?;

            self.width = width;
            self.height = height;
            self.broken = false;
            Ok(())
        }

        /// Waits for `events` on the device; the returned events, or a timeout error.
        fn poll(&self, events: i16, deadline: Instant) -> io::Result<i16> {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
                }
                let mut fd = libc::pollfd { fd: self.file.as_raw_fd(), events, revents: 0 };
                // SAFETY: one valid pollfd.
                let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32) };
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if ready == 0 {
                    continue;
                }
                if fd.revents & libc::POLLERR != 0 {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                return Ok(fd.revents);
            }
        }

        /// Takes a free input buffer for a `width` x `height` frame ([`pending`](Self::pending));
        /// returns its stride and rows.
        pub fn begin(&mut self, width: usize, height: usize) -> io::Result<(usize, usize)> {
            if !(super::MIN_SIZE..=super::MAX_SIZE).contains(&width) || !(super::MIN_SIZE..=super::MAX_SIZE).contains(&height) {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            let (even_width, even_height) = ((width + 1) & !1, (height + 1) & !1);
            if self.broken || even_width != self.width || even_height != self.height {
                self.configure(even_width, even_height)?;
            }
            // Unknown queue state after a failure: rebuild the streams on the next call.
            let index = self.begin_inner().inspect_err(|_| self.broken = true)?;
            self.out_pending = Some(index);
            Ok((self.out_stride, self.out_rows))
        }

        /// The input buffer taken by `begin`; empty when there is none.
        pub fn pending(&mut self) -> &mut [u8] {
            match self.out_pending {
                // SAFETY: the mmap'd input buffer, at least out_used bytes long (checked
                // in configure) and not queued until `finish`.
                Some(index) => unsafe { std::slice::from_raw_parts_mut(self.out[index].ptr, self.out_used) },
                None => &mut [],
            }
        }

        fn begin_inner(&mut self) -> io::Result<usize> {
            if let Some(index) = self.held_cap.take() {
                self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0)?;
            }
            self.join.clear();
            self.out_pending = None;
            self.reclaim_outputs()?;
            let deadline = Instant::now() + ENCODE_TIMEOUT;
            loop {
                if let Some(index) = self.out.iter().position(|m| !m.queued) {
                    return Ok(index);
                }
                self.poll(libc::POLLOUT, deadline)?;
                match self.dequeue(sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
        }

        /// Encodes the frame filled after `begin`; returns where the output is and
        /// whether it is a keyframe.
        pub fn finish(&mut self, force_idr: bool) -> io::Result<(Output, bool)> {
            let index = match self.out_pending.take() {
                Some(index) if !self.broken => index,
                _ => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
            };
            if force_idr {
                let _ = self.set_control(sys::CID_FORCE_KEY_FRAME, 1);
            }
            self.finish_inner(index).map_err(|failure| {
                // Unknown queue state: rebuild the streams on the next call. A frame the
                // driver flagged as lost leaves them usable.
                if !failure.usable {
                    self.broken = true;
                }
                failure.error
            })
        }

        fn finish_inner(&mut self, out_index: usize) -> Result<(Output, bool), Failure> {
            self.queue(sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE, out_index, self.out_used)?;
            let deadline = Instant::now() + ENCODE_TIMEOUT;
            loop {
                let ready = self.poll(libc::POLLIN | libc::POLLOUT, deadline)?;
                if ready & libc::POLLOUT != 0 {
                    match self.dequeue(sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE) {
                        Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e.into()),
                        _ => {}
                    }
                }
                if ready & libc::POLLIN == 0 {
                    continue;
                }
                let (index, flags, offset, used) = match self.dequeue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE) {
                    Ok(dequeued) => dequeued,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e.into()),
                };
                if used > self.cap[index].len || offset > used {
                    let _ = self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0);
                    return Err(io::Error::from_raw_os_error(libc::EIO).into());
                }
                if flags & sys::BUF_FLAG_ERROR != 0 {
                    // Frame lost, stream still usable.
                    self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0)?;
                    return Err(Failure { error: io::Error::from_raw_os_error(libc::EIO), usable: true });
                }
                let len = used - offset;
                if len == 0 {
                    self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0)?;
                    continue;
                }
                // SAFETY: inside the mmap'd capture buffer (checked above).
                let data = unsafe { std::slice::from_raw_parts(self.cap[index].ptr.add(offset), len) };
                let (slice, idr) = h264_scan(data);
                if !slice {
                    // SPS/PPS/SEI only: keep it and wait for the slice.
                    self.join.extend_from_slice(data);
                    self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0)?;
                    continue;
                }
                let key_frame = idr || flags & sys::BUF_FLAG_KEYFRAME != 0;
                if !self.join.is_empty() {
                    self.join.extend_from_slice(data);
                    self.queue(sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE, index, 0)?;
                    return Ok((Output::Joined, key_frame));
                }
                self.held_cap = Some(index);
                return Ok((Output::Capture { index, offset, len }, key_frame));
            }
        }

        /// The bytes of an `Output` of the last `finish`.
        pub fn output(&self, output: &Output) -> &[u8] {
            match *output {
                Output::Joined => &self.join,
                Output::Capture { index, offset, len } => {
                    // SAFETY: the held capture buffer, checked in finish; it is not requeued
                    // before the next call on this device.
                    unsafe { std::slice::from_raw_parts(self.cap[index].ptr.add(offset), len) }
                }
            }
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.release_buffers();
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod device {
    use std::io;

    use super::V4l2Options;

    fn no_device() -> io::Error {
        io::Error::from_raw_os_error(19) // ENODEV
    }

    pub fn probe(_: &str) -> bool {
        false
    }

    pub enum Output {}

    pub enum Device {}

    impl Device {
        pub fn open(_: &V4l2Options, _: u32) -> io::Result<Device> {
            Err(no_device())
        }
        pub fn begin(&mut self, _: usize, _: usize) -> io::Result<(usize, usize)> {
            match *self {}
        }
        pub fn pending(&mut self) -> &mut [u8] {
            match *self {}
        }
        pub fn finish(&mut self, _: bool) -> io::Result<(Output, bool)> {
            match *self {}
        }
        pub fn output(&self, _: &Output) -> &[u8] {
            match *self {}
        }
    }
}

/// One hardware encoder (one thread at a time).
pub struct V4l2Encoder {
    device: device::Device,
}

impl V4l2Encoder {
    /// True if `device` is a V4L2 M2M encoder from RGB565 to H.264. Never fails.
    pub fn is_available(device: &str) -> bool {
        device::probe(device)
    }

    pub fn open(options: &V4l2Options) -> io::Result<V4l2Encoder> {
        let bitrate = if options.bitrate == 0 { 4_000_000 } else { options.bitrate };
        let device = device::Device::open(options, bitrate).map_err(|e| io::Error::new(e.kind(), format!("v4l2 open {}: {e}", options.device)))?;
        Ok(V4l2Encoder { device })
    }

    /// Starts a frame and returns the layout of the driver buffer to fill
    /// ([`pending_frame`](Self::pending_frame), valid until the next call). The encoder
    /// works on even sizes; odd sizes need the last column and row repeated.
    pub fn begin_frame(&mut self, width: usize, height: usize) -> io::Result<FrameLayout> {
        if width < MIN_SIZE || height < MIN_SIZE {
            return Err(invalid("frames must be at least 32x32"));
        }
        let (stride, rows) = self.device.begin(width, height).map_err(|e| io::Error::new(e.kind(), format!("v4l2 begin: {e}")))?;
        Ok(FrameLayout { stride, rows })
    }

    /// The driver buffer [`begin_frame`](Self::begin_frame) returned; empty when no
    /// frame was begun.
    pub fn pending_frame(&mut self) -> &mut [u8] {
        self.device.pending()
    }

    /// Encodes the frame filled after [`begin_frame`](Self::begin_frame). Returns the
    /// encoded data (valid until the next call) and whether it is a keyframe.
    pub fn finish_frame(&mut self, force_idr: bool) -> io::Result<(&[u8], bool)> {
        let (output, key_frame) = self.device.finish(force_idr).map_err(|e| io::Error::new(e.kind(), format!("v4l2 encode: {e}")))?;
        Ok((self.device.output(&output), key_frame))
    }

    /// Encodes an RGB565 frame (`stride` bytes per line): one H.264 access unit (Annex B,
    /// SPS/PPS in front of every IDR).
    pub fn encode(&mut self, rgb565: &[u8], width: usize, height: usize, stride: usize, force_idr: bool) -> io::Result<(&[u8], bool)> {
        let needed = stride.checked_mul(height.saturating_sub(1)).and_then(|v| v.checked_add(width.checked_mul(2)?));
        let valid = (MIN_SIZE..=MAX_SIZE).contains(&width) && (MIN_SIZE..=MAX_SIZE).contains(&height) && stride >= width * 2;
        if !valid || needed.is_none_or(|n| rgb565.len() < n) {
            return Err(invalid("bad RGB565 frame geometry"));
        }
        let FrameLayout { stride: out_stride, .. } = self.begin_frame(width, height)?;
        let (even_width, even_height) = ((width + 1) & !1, (height + 1) & !1);
        copy_rgb565(self.pending_frame(), out_stride, rgb565, stride, width, height, even_width, even_height);
        self.finish_frame(force_idr)
    }
}

/// Copies RGB565 lines into the driver buffer; an odd width or height repeats the last
/// pixel or line up to the even size the encoder works on.
#[allow(clippy::too_many_arguments)]
fn copy_rgb565(dst: &mut [u8], dst_stride: usize, src: &[u8], src_stride: usize, width: usize, height: usize, even_width: usize, even_height: usize) {
    let row = width * 2;
    for y in 0..height {
        let d = &mut dst[y * dst_stride..y * dst_stride + even_width * 2];
        d[..row].copy_from_slice(&src[y * src_stride..y * src_stride + row]);
        if even_width > width {
            d.copy_within(row - 2..row, row);
        }
    }
    if even_height > height {
        let last = (height - 1) * dst_stride;
        dst.copy_within(last..last + even_width * 2, height * dst_stride);
    }
}

#[cfg(test)]
mod tests {
    use super::sys::*;
    use super::*;
    use std::mem::{offset_of, size_of};

    /// The values of `linux/videodev2.h` on arm64 (Debian bookworm, gcc `sizeof` and
    /// `offsetof`); the layout is the same on every 64-bit Linux.
    #[test]
    fn abi_matches_the_kernel_header() {
        assert_eq!(size_of::<Capability>(), 104);
        assert_eq!(offset_of!(Capability, capabilities), 84);
        assert_eq!(offset_of!(Capability, device_caps), 88);
        assert_eq!(size_of::<FmtDesc>(), 64);
        assert_eq!(offset_of!(FmtDesc, pixelformat), 44);
        assert_eq!(size_of::<Format>(), 208);
        assert_eq!(offset_of!(Format, pix_mp), 8);
        assert_eq!(size_of::<PixFormatMplane>(), 192);
        assert_eq!(offset_of!(PixFormatMplane, plane_fmt), 20);
        assert_eq!(offset_of!(PixFormatMplane, num_planes), 180);
        assert_eq!(size_of::<PlanePixFormat>(), 20);
        assert_eq!(offset_of!(PlanePixFormat, bytesperline), 4);
        assert_eq!(size_of::<RequestBuffers>(), 20);
        assert_eq!(size_of::<Plane>(), 64);
        assert_eq!(offset_of!(Plane, m), 8);
        assert_eq!(offset_of!(Plane, data_offset), 16);
        assert_eq!(size_of::<Buffer>(), 88);
        assert_eq!(offset_of!(Buffer, timestamp), 24);
        assert_eq!(offset_of!(Buffer, timecode), 40);
        assert_eq!(offset_of!(Buffer, sequence), 56);
        assert_eq!(offset_of!(Buffer, memory), 60);
        assert_eq!(offset_of!(Buffer, planes), 64);
        assert_eq!(offset_of!(Buffer, length), 72);
        assert_eq!(offset_of!(Buffer, request_fd), 80);
        assert_eq!(size_of::<StreamParm>(), 204);
        assert_eq!(offset_of!(StreamParm, parm), 4);
        assert_eq!(size_of::<Control>(), 8);

        assert_eq!(
            [QUERYCAP, ENUM_FMT, S_FMT, REQBUFS, QUERYBUF, QBUF, DQBUF, STREAMON, STREAMOFF, S_PARM, S_CTRL],
            [0x80685600, 0xc0405602, 0xc0d05605, 0xc0145608, 0xc0585609, 0xc058560f, 0xc0585611, 0x40045612, 0x40045613, 0xc0cc5616, 0xc008561c]
        );
        assert_eq!([PIX_FMT_RGB565, PIX_FMT_H264], [0x50424752, 0x34363248]);
        assert_eq!(
            [CID_BITRATE_MODE, CID_BITRATE, CID_H264_I_PERIOD, CID_REPEAT_SEQ_HEADER, CID_B_FRAMES, CID_H264_PROFILE, CID_FORCE_KEY_FRAME],
            [0x9909ce, 0x9909cf, 0x990a66, 0x9909e2, 0x9909ca, 0x990a6b, 0x9909e5]
        );
    }

    #[test]
    fn h264_scan_finds_slices_and_idr() {
        let sps_pps = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce];
        assert_eq!(h264_scan(&sps_pps), (false, false));
        assert_eq!(h264_scan(&[0, 0, 1, 0x65, 0x88]), (true, true));
        assert_eq!(h264_scan(&[0, 0, 1, 0x41, 0x9a]), (true, false));
        // The first slice tells: the rest of the (uncached) buffer is not read.
        let idr = [&sps_pps[..], &[0, 0, 0, 1, 0x65, 0x88]].concat();
        assert_eq!(h264_scan(&idr), (true, true));
        assert_eq!(h264_scan(&[&[0, 0, 1, 0x41, 0x9a], &idr[..]].concat()), (true, false));
    }

    #[test]
    fn odd_sizes_repeat_the_last_pixel_and_line() {
        // 3x3 source (6 bytes per line) into a 4x4 buffer with an 8-byte stride.
        let src: Vec<u8> = (0..18).collect();
        let mut dst = vec![0xffu8; 32];
        copy_rgb565(&mut dst, 8, &src, 6, 3, 3, 4, 4);
        assert_eq!(&dst[0..8], &[0, 1, 2, 3, 4, 5, 4, 5]);
        assert_eq!(&dst[16..24], &[12, 13, 14, 15, 16, 17, 16, 17]);
        assert_eq!(&dst[24..32], &dst[16..24].to_vec()[..]);
    }

    #[test]
    fn no_device_is_unavailable() {
        assert!(!V4l2Encoder::is_available("/nonexistent/video11"));
        assert!(V4l2Encoder::open(&V4l2Options { device: "/nonexistent/video11".into(), ..V4l2Options::default() }).is_err());
    }
}
