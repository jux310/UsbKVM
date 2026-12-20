//! UsbKVM video: the frame publisher, the published frame store, JPEG (libturbojpeg,
//! linked statically) and V4L2 M2M encoders, and the rect and H.264 stream hubs.
//! See ARCHITECTURE.md (video section) for how the pieces fit together.

#[cfg(not(target_endian = "little"))]
compile_error!("RGB565 frames are handled as little-endian bytes");

pub mod encoder;
pub mod h264;
pub mod jpeg;
pub mod publisher;
pub mod rects;
pub mod source;
pub mod stats;
pub mod store;
pub mod sync;
pub mod synthetic;
pub mod tiles;
pub mod v4l2;
pub mod wire;
pub mod yuv;

pub use encoder::{EncoderSettings, FrameEncoder, JpegFrameEncoder, JpegInput};
pub use h264::{H264Hub, H264Options, H264Packet, H264Subscription};
pub use jpeg::Subsampling;
pub use publisher::{FlushWaiter, Publisher, PublisherOptions};
pub use rects::{RectPacket, RectStreamHub, RectSubscription};
pub use source::{ChunkMap, Frame16, FrameSource, SourceLock, Written};
pub use store::{ChangeSince, Client, FrameGuard, FrameStore, UpdateWaiter};
pub use tiles::{DirtyTiles, Rect};

/// RGB565 pixels as their little-endian bytes.
pub fn as_le_bytes(pixels: &[u16]) -> &[u8] {
    // SAFETY: u16 has no padding and u8 has alignment 1; little-endian is checked above.
    unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast::<u8>(), std::mem::size_of_val(pixels)) }
}
