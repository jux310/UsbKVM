//! JPEG rects stream (`image/mjpeg+rects`), repeated: a 12-byte little-endian header (screen
//! width and height, rect x and y as uint16, JPEG length as uint32) followed by the JPEG of
//! that rect.

use std::cell::Cell;
use std::rc::Rc;

use js_sys::{Array, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortSignal, Blob, BlobPropertyBag, CanvasRenderingContext2d, HtmlCanvasElement, ImageBitmap};

use super::{BodyReader, Hooks, u16_le, u32_le};
use crate::dom::{Interval, error_message, window};
use crate::http::{Req, Res, content_type, fetch, status_text};

const CONTENT_TYPE: &str = "image/mjpeg+rects";
const HEADER_SIZE: usize = 12;
/// A larger rect image drops the stream.
const MAX_IMAGE: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Default)]
pub struct Stats {
    /// Images drawn (one per changed rectangle)
    pub images: u64,
    /// Bytes received
    pub bytes: u64,
}

/// Streams JPEG rects from `url` into `canvas` until the stream ends, fails or `signal` aborts.
/// `on_params` gets the server's JPEG quality and subsampling.
pub async fn fetch_rects(
    url: &str,
    canvas: &HtmlCanvasElement,
    signal: &AbortSignal,
    hooks: &Hooks,
    on_params: impl Fn(Option<String>, Option<String>),
    on_stats: impl Fn(Stats) + 'static,
) -> Res<()> {
    let context: CanvasRenderingContext2d = canvas.get_context("2d").ok().flatten().and_then(|c| c.dyn_into().ok()).ok_or("Invalid canvas")?;
    context.set_image_smoothing_enabled(false);

    let response = fetch(url, Req { accept: Some(CONTENT_TYPE), signal: Some(signal), ..Default::default() }).await?;
    if !response.ok() {
        return Err(status_text(&response));
    } else if content_type(&response) != CONTENT_TYPE {
        return Err("Received invalid content type from server".into());
    }
    let header = |name: &str| response.headers().get(name).ok().flatten();
    on_params(header("X-Jpeg-Quality"), header("X-Jpeg-Subsampling"));

    let mut reader = BodyReader::new(&response)?;
    (hooks.on_ready)().await;

    let stats = Rc::new(Cell::new(Stats::default()));
    let _stats_timer = {
        let stats = stats.clone();
        Interval::new(1000, move || on_stats(stats.get()))
    };

    let (mut width, mut height) = (0, 0);
    loop {
        let Some(head) = reader.read_exact(HEADER_SIZE).await? else { return Ok(()) };
        let (screen_width, screen_height) = (u16_le(head, 0), u16_le(head, 2));
        let (x, y) = (u16_le(head, 4), u16_le(head, 6));
        let length = u32_le(head, 8) as usize;
        if length > MAX_IMAGE {
            return Err("Image too big".into());
        }
        if (screen_width, screen_height) != (width, height) {
            (width, height) = (screen_width, screen_height);
            if canvas.width() != u32::from(width) || canvas.height() != u32::from(height) {
                canvas.set_width(width.into());
                canvas.set_height(height.into());
                (hooks.on_resize)();
            }
        }
        let Some(jpeg) = reader.read_exact(length).await? else { return Ok(()) };
        let blob = jpeg_blob(jpeg)?;
        let mut s = stats.get();
        s.bytes += (HEADER_SIZE + length) as u64;
        stats.set(s);

        let promise = window().create_image_bitmap_with_blob(&blob).map_err(|e| error_message(&e))?;
        let bitmap: ImageBitmap = JsFuture::from(promise).await.map_err(|e| error_message(&e))?.unchecked_into();
        let drawn = context.draw_image_with_image_bitmap(&bitmap, x.into(), y.into());
        bitmap.close();
        drawn.map_err(|e| error_message(&e))?;

        let mut s = stats.get();
        s.images += 1;
        stats.set(s);
        if s.images == 1 {
            (hooks.on_first_frame)();
        }
    }
}

fn jpeg_blob(jpeg: &[u8]) -> Res<Blob> {
    let options = BlobPropertyBag::new();
    options.set_type("image/jpeg");
    let parts = Array::of1(&Uint8Array::from(jpeg));
    Blob::new_with_u8_array_sequence_and_options(&parts, &options).map_err(|e| error_message(&e))
}
