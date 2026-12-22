//! The screen streams: H.264 over WebRTC ([`webrtc`]) and JPEG rects ([`mjpeg`]),
//! and what they share: their callbacks, their errors and reading a fetch response body in
//! exact-size pieces (frame headers and payloads) with the default reader, which works in
//! every browser, Safari included.

pub mod mjpeg;
pub mod webrtc;

use std::rc::Rc;

use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{ReadableStream, ReadableStreamDefaultReader, Response};

use crate::dom::{error_message, ignore};
use crate::http::Res;
use crate::input_queue::LocalFuture;

/// Callbacks of a stream.
pub struct Hooks {
    /// The stream is open (before the first frame).
    pub on_ready: Rc<dyn Fn() -> LocalFuture<()>>,
    /// The first frame is drawn.
    pub on_first_frame: Rc<dyn Fn()>,
    /// The canvas took the screen's new size.
    pub on_resize: Rc<dyn Fn()>,
}

#[derive(Debug, Clone)]
pub enum VideoError {
    /// The server or the browser cannot do H.264: use the JPEG stream instead.
    Unavailable(String),
    Other(String),
}

impl VideoError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(m) | Self::Other(m) => m,
        }
    }
}

impl From<String> for VideoError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

pub struct BodyReader {
    reader: ReadableStreamDefaultReader,
    buffer: Vec<u8>,
    start: usize,
}

impl BodyReader {
    pub fn new(response: &Response) -> Res<Self> {
        let body: ReadableStream = response.body().ok_or("Empty response")?;
        let reader: ReadableStreamDefaultReader = body.get_reader().unchecked_into();
        Ok(Self { reader, buffer: Vec::with_capacity(1 << 20), start: 0 })
    }

    /// Reads until `n` bytes are buffered and returns them; `None` when the stream ends first.
    pub async fn read_exact(&mut self, n: usize) -> Res<Option<&[u8]>> {
        while self.buffer.len() - self.start < n {
            if self.start > 0 && self.start >= self.buffer.len() / 2 {
                self.buffer.drain(..self.start);
                self.start = 0;
            }
            let result = JsFuture::from(self.reader.read()).await.map_err(|e| error_message(&e))?;
            if Reflect::get(&result, &"done".into()).ok().and_then(|d| d.as_bool()).unwrap_or(true) {
                return Ok(None);
            }
            let chunk: Uint8Array = Reflect::get(&result, &"value".into()).map_err(|e| error_message(&e))?.unchecked_into();
            let at = self.buffer.len();
            self.buffer.resize(at + chunk.length() as usize, 0);
            chunk.copy_to(&mut self.buffer[at..]);
        }
        let piece = &self.buffer[self.start..self.start + n];
        self.start += n;
        Ok(Some(piece))
    }
}

impl Drop for BodyReader {
    /// Stops the download (the stream ended, failed or was aborted).
    fn drop(&mut self) {
        ignore(&self.reader.cancel());
        self.reader.release_lock();
    }
}

pub fn u16_le(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub fn u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
