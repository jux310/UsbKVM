//! The screen streams: H.264 over WebRTC ([`webrtc`]) and JPEG rects ([`mjpeg`]),
//! and what they share: their callbacks, their errors, when to do without H.264, and reading a fetch response body in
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

/// Callbacks of a stream.
pub struct Hooks {
    /// The first frame is drawn.
    pub on_first_frame: Rc<dyn Fn()>,
    /// The canvas took the screen's new size.
    pub on_resize: Rc<dyn Fn()>,
}

#[derive(Debug, Clone)]
pub enum VideoError {
    /// The server or the browser cannot do H.264: use the JPEG stream instead.
    Unavailable(String),
    /// The request got no answer from the server, which says nothing about H.264.
    Unreachable(String),
    Other(String),
}

impl VideoError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(m) | Self::Unreachable(m) | Self::Other(m) => m,
        }
    }
}

impl From<String> for VideoError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// H.264 streams in a row without a frame before Auto uses JPEG.
const MAX_H264_FAILURES: u32 = 3;

/// Whether H.264 can be used, from how the streams ended.
pub struct H264 {
    /// Why it cannot, once found out.
    unavailable: Option<String>,
    /// Streams in a row that failed or ended before showing a frame.
    failures: u32,
}

impl H264 {
    /// `unsupported`: why this browser cannot play it, if so.
    pub fn new(unsupported: Option<String>) -> Self {
        Self { unavailable: unsupported, failures: 0 }
    }

    pub fn unavailable(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    pub fn on_frame(&mut self) {
        self.failures = 0;
    }

    /// An H.264 stream failed. Only with `auto` do failures lead to JPEG: a codec picked by
    /// hand keeps being retried.
    pub fn on_failure(&mut self, error: &VideoError, auto: bool) {
        match error {
            VideoError::Unavailable(reason) => self.unavailable = Some(reason.clone()),
            VideoError::Unreachable(_) => {}
            VideoError::Other(_) => {
                self.failures += 1;
                if self.failures >= MAX_H264_FAILURES && auto {
                    self.unavailable = Some(format!("the stream failed {MAX_H264_FAILURES} times"));
                }
            }
        }
    }

    /// A JPEG stream ended or failed: the server or the network changed, so H.264 gets another
    /// try. One is enough after it failed before: where its UDP packets do not pass, each try
    /// costs ten seconds without video.
    pub fn on_jpeg_end(&mut self, unsupported: Option<String>) {
        self.unavailable = unsupported;
        self.failures = self.failures.min(MAX_H264_FAILURES - 1);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> VideoError {
        VideoError::Other("The WebRTC connection failed".into())
    }

    #[test]
    fn auto_uses_jpeg_after_three_failures_in_a_row() {
        let mut h264 = H264::new(None);
        h264.on_failure(&failed(), true);
        h264.on_failure(&failed(), true);
        h264.on_frame();
        h264.on_failure(&failed(), true);
        h264.on_failure(&failed(), true);
        assert_eq!(h264.unavailable(), None);
        h264.on_failure(&failed(), true);
        assert_eq!(h264.unavailable(), Some("the stream failed 3 times"));
    }

    #[test]
    fn an_unreachable_server_or_a_codec_picked_by_hand_keeps_h264() {
        let mut h264 = H264::new(None);
        for _ in 0..10 {
            h264.on_failure(&VideoError::Unreachable("Failed to fetch".into()), true);
            h264.on_failure(&failed(), false);
        }
        assert_eq!(h264.unavailable(), None);
    }

    #[test]
    fn a_server_without_h264_gets_jpeg_at_once() {
        let mut h264 = H264::new(None);
        h264.on_failure(&VideoError::Unavailable("404".into()), true);
        assert_eq!(h264.unavailable(), Some("404"));
        h264.on_jpeg_end(None);
        assert_eq!(h264.unavailable(), None);
    }

    #[test]
    fn h264_gets_one_try_after_each_jpeg_stream() {
        let mut h264 = H264::new(None);
        for _ in 0..3 {
            h264.on_failure(&failed(), true);
        }
        h264.on_jpeg_end(None);
        assert_eq!(h264.unavailable(), None);
        h264.on_failure(&failed(), true);
        assert!(h264.unavailable().is_some());
        h264.on_jpeg_end(Some("no WebRTC in this browser".into()));
        assert_eq!(h264.unavailable(), Some("no WebRTC in this browser"));
    }
}
