//! USB gadget plumbing for UsbKVM on Linux (see ARCHITECTURE.md):
//!
//! - [`configfs`]: the gadget, its strings, configs, FunctionFS and HID
//!   functions, function links, UDC binding and removal.
//! - [`udc`]: UDC names, state and soft connect.
//! - [`devutils`]: mounting FunctionFS, finding `/dev` nodes.
//! - [`ffs`]: FunctionFS ep0 (descriptors, strings, events, control
//!   requests through [`ffs::ControlHandler`]) and endpoint files.
//! - [`aio`]: [`aio::BulkReader`], bulk OUT reads with Linux AIO that keep N
//!   reads queued at all times.
//! - [`hid`]: HID report descriptors, report writer, LED reader.
//! - [`desc`]: the FunctionFS wire formats.
//!
//! The wire formats, HID descriptors and ConfigFS attribute formats are pure and
//! tested on any OS; ep0, AIO and mounting are `cfg(target_os = "linux")`.

pub mod desc;
pub mod devutils;
pub mod hid;
pub mod udc;

#[cfg(unix)]
pub mod configfs;

#[cfg(target_os = "linux")]
pub mod aio;
#[cfg(target_os = "linux")]
pub mod ffs;

pub use desc::{ControlRequest, Descriptor, EndpointDescriptor, Event, InterfaceDescriptor};
