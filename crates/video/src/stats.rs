//! Counters for the statistics line (its video part).
//! Durations are in nanoseconds. They only grow; readers print differences.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        /// A snapshot of the counters.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct VideoStats {
            $(pub $name: u64,)*
        }

        struct Counters {
            $($name: AtomicU64,)*
        }

        static COUNTERS: Counters = Counters {
            $($name: AtomicU64::new(0),)*
        };

        /// The counts since the process started.
        pub fn totals() -> VideoStats {
            VideoStats {
                $($name: COUNTERS.$name.load(Ordering::Relaxed),)*
            }
        }

        #[allow(non_camel_case_types, dead_code)]
        #[derive(Clone, Copy)]
        pub(crate) enum Counter {
            $($name,)*
        }

        pub(crate) fn add(counter: Counter, value: u64) {
            match counter {
                $(Counter::$name => COUNTERS.$name.fetch_add(value, Ordering::Relaxed),)*
            };
        }
    };
}

counters!(
    // Publisher
    frames_copied,
    frame_copy_ns,
    publish_wait_ns,
    full_diffs,
    sync_timeouts,
    sync_publishes,
    decoder_stall_ns,
    // JPEG rect streams
    video_frames_encoded,
    video_encode_ns,
    video_rects,
    video_bytes,
    video_latency_ns,
    video_latency_samples,
    // H.264
    h264_frames,
    h264_key_frames,
    h264_encode_ns,
    h264_bytes,
    h264_latency_ns,
    h264_latency_samples,
);

pub(crate) fn add_duration(counter: Counter, value: Duration) {
    add(counter, value.as_nanos() as u64);
}
