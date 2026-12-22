//! The UsbKVM web UI, compiled to WebAssembly: `cargo xtask web` builds it with wasm-bindgen
//! into `target/web/kvm` next to `viewer.html` and its styles, and the daemon embeds that.
//! The API types are the daemon's own (`usbkvm-api`).
//!
//! The logic that needs no browser (keys and layouts, the input request queues, mouse
//! positions and the wheel, when to fall back to JPEG) is tested natively with `cargo test`.

pub mod api;
pub mod dom;
pub mod http;
pub mod idle;
pub mod input_queue;
pub mod keys;
pub mod lock;
pub mod notice;
pub mod overlay;
pub mod phone_keyboard;
pub mod pi_settings;
pub mod pointer;
#[cfg(feature = "contrast-probe")]
pub mod probe;
pub mod settings;
pub mod setup;
pub mod video;
pub mod viewer;

use wasm_bindgen::prelude::*;

/// Runs when the module is loaded (`viewer.html` imports `viewer.js` and calls its `init`).
#[wasm_bindgen(start)]
pub fn start() {
    std::panic::set_hook(Box::new(|info| dom::console_error(&info.to_string())));
    viewer::start();
    #[cfg(feature = "contrast-probe")]
    probe::install();
}
