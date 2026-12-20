//! UsbKVM's DisplayLink device model: registers, framebuffer, command
//! decoding, dirty map, EDID, vendor descriptor and vendor control requests,
//! and the frame-sync helpers.
//!
//! [`Device`] holds the registers, the 16 MiB framebuffer with slack, the
//! decompression tables and the dirty map, and processes command streams
//! (see [`Device::process`] for how many bytes each call consumes). Comp16 and
//! Comp8 (only walked: the 8-bit plane is not displayed) come from dldecode.
//! [`SequentialDecoder`] and [`ParallelDecoder`] run it on USB transfers under
//! the lock shared with the frame publisher ([`SharedDevice`], [`Observer`]).
//! No I/O: it builds and tests anywhere.

pub mod commands;
pub mod decoder;
pub mod device;
pub mod dirty;
pub mod edid;
pub mod registers;
pub mod replay;
pub mod sync;
pub mod vendor;

pub use commands::DecodeError;
pub use decoder::{NoObserver, Observer, ParallelDecoder, ParallelStats, SequentialDecoder, SharedDevice, TransferInfo};
pub use device::{Device, Events, FB_LEN, Frame16, INITIAL_PIXEL, Mode, RAM_LEN, Step};
pub use dirty::DirtyMap;
/// The most a decoder carries of an unfinished command into the next transfer.
pub use dldecode::par::MAX_CARRY;
pub use edid::Edid;
pub use sync::{ends_with_frame_sync, only_frame_sync};
pub use vendor::{ControlReply, ControlRequest, VendorDescriptor};
