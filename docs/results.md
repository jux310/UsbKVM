# Measurements on a Raspberry Pi Zero 2 W

Measurements of the Rust daemon and of the parts it is built from. Setup: Raspberry
Pi OS Lite 64-bit, Pi on 2.4/5 GHz Wi-Fi and powered by the target's USB port. Target:
MSI Modern 14 laptop with Windows 11 and the DisplayLink driver from Windows Update,
the Pi on one of its USB-A 2.0 ports. Workloads: a test page shown full screen on the
target (idle clock, scroll, terminal, full-screen motion), with the daemon's
`--statistics` line and CPU and memory sampled on the Pi; raw data in `bench-live.csv`
and `boot-results.csv`.

## Decoder

Stream recorded from Windows with `USBKVM_DL_RECORD` during the scroll
workload: 99.9 MB, 9.5 s, 425 transfers, decompression table with 512 nodes.
By bytes: Comp16 87%, Comp8 11% (Windows sends 24-bit color as a 16-bit and an
8-bit plane), fills and registers 3%. Replayed on the Pi at 1 GHz, decode
only, median of the runs.

Each input byte is one table lookup whose address depends on the previous
lookup. On the in-order Cortex-A53 that chain of dependent loads (about 54
cycles per byte) sets the speed.

Same recording, Pi at 1 GHz (2026-11-25):

| Decoder | MB/s |
|-|-|
| Byte table (4 MB) | 17.3 |
| Nibble tables (128 KB) | 24.4 |
| Nibble tables, Comp8 walked without writes (`crates/dldecode`) | 26.0 |
| Parallel transfers, 2 workers | 49.5 |
| Parallel transfers, 3 workers | 68 |
| Parallel transfers, 4 workers | 79 |

Every variant gives the same framebuffer SHA-256. A split chain/colors table layout
was slower (23.1 MB/s) and dropped.

## VideoCore hardware encoder (`/dev/video11`), one frame in flight

Measured with a standalone V4L2 benchmark on scrolling content:

| Encoder | Resolution | Latency (median) | fps | Bytes/frame | CPU |
|-|-|-|-|-|-|
| H.264 VBR 4 Mbit/s | 1280x720 | 13.6 ms | 73 | 5 KB (P) | 17% |

Software JPEG (libjpeg-turbo, quality 90, 4:4:4) takes 41-47 ms per 1280x720
frame. H.264 at 1080p is too slow for interactive use (26-44 fps, 34-94 ms).

`crates/video/src/v4l2.rs` wraps the encoder for the daemon. Measured around the
whole call including the copy into the driver buffer (one frame in flight,
`nice -n 19`, service running) on a padded-stride RGB565 frame
(`crates/video/examples/video_bench.rs`):

| Encoder | Resolution | Median | p95 | Bytes/frame |
|-|-|-|-|-|
| H.264 4 Mbit/s, scrolling | 1280x720 | 15.6 ms | 23.0 ms | 3 KB (P), 275 KB (IDR) |
| H.264 4 Mbit/s, scrolling | 1920x1080 | 33.5 ms | 36.5 ms | 2 KB (P), 680 KB (IDR) |

The first frame after a size change costs 31-85 ms.

## H.264 to the browser

One shared VideoCore encoder (records of `video/h264+frames`, 12-byte header per
access unit, inside the daemon), Constrained Baseline, no B-frames, SPS/PPS before
every IDR, VBR 6 Mbit/s at a nominal 30 fps, frames on changes. The hub
asks the publisher for the next frame as soon as the current one is copied
into the encoder, so the diff runs while the VideoCore encodes (before that:
50 ms mean, 12.7 fps on the same recording).

Synthetic run (desktop-like pattern
scrolled 4 lines per update, 30 full-screen updates/s, 5 s, one viewer):

| Size | fps | Encode + copy into the driver | Changed to sent, mean / p95 | Stream out | Process CPU |
|-|-|-|-|-|-|
| 1280x720 | 30.2 | 15.5 + 1.7 ms | 17.7 / 23.4 ms | 350 kB/s | 16-17% |
| 1920x1080 | 27.6 | 32.7 + 3.7 ms | 53.3 / 78.1 ms | 503 kB/s | 30-31% |

At 1080p the encoder cannot keep up with 30 full-screen changes per second, so
frames queue and latency grows; at 720p it keeps up with room to spare.

Quality of the final frame of the recording (decoded with ffmpeg, against the
framebuffer with RGB565 expanded by bit replication, as the firmware does):
2 Mbit/s 28.7 dB, 4 Mbit/s 30.2 dB, 6 Mbit/s 30.8 dB, 8 Mbit/s 31.0 dB. The
4:2:0 round trip alone caps this frame at 34.1 dB (luma reaches 36.3 dB at
4 Mbit/s). Re-encoding the unchanged screen after a change gained 0.1-0.4 dB
and a QP floor of 10 changed nothing, so both were dropped. The SPS signals
BT.709 limited range.

Checks: the replay H.264 viewers parse every access unit (SPS/PPS/IDR first,
Constrained Baseline, I and P slices only, keyframe flags match IDR slices, no
gap without a keyframe after it). Two viewers share one encode per frame. With
one of two viewers taking 150 ms per frame, it restarts at forced keyframes (at
most one per second) and the other is unaffected apart from the extra IDR bytes.
A single slow viewer never overflows: frames are only encoded when it has room.
Replay RSS 33-37 MB.

## Rust daemon, replay on the Pi (2026-11-25)

`usbkvm --replay /var/tmp/dl-scroll-40m.bin` (the Rust daemon from
`cargo xtask build-pi`: real decoder, publisher, encoders, HTTP and web UI, no
gadget) on ports 18080/18443, `nice -n 19` under `flock /tmp/pi-bench.lock`,
live service idle, 20 s windows, 3 decode workers, JPEG q80 4:2:0 from YUV.

Decoder parity: framebuffer SHA-256 `009A284BC921B943` after one pass with 0
and 3 workers. Every run below printed the same hash; splitting every transfer at
arbitrary points (1009, 10007, 65536 bytes) gives the same hash too.

| Stream, viewer on the Pi (curl to 127.0.0.1) | Published fps | Encoded fps | Encode | Decoded to sent | Out | Process CPU (1 core = 100%) | RSS anon / total |
|-|-|-|-|-|-|-|-|
| JPEG rects, Rust | 34.6 | 19.3 | 19.1 ms | 35.6 ms | 2.9 MB/s | 75% | 33 / 75 MB |
| H.264 6 Mbit/s, Rust | 33.0 | 19.3 | 28.4 ms | 38.1 ms | 480 kB/s | 56% | 29 / 71 MB |

"Published fps" counts the publisher's diffs at frame syncs; "Decoded to sent" is the `Latency` /
`H.264 latency` of the statistics line. Total RSS includes the mapped
recording (40 MB of reclaimable page cache); anonymous memory is what the
daemon itself uses. Over Wi-Fi to the Mac (curl) the JPEG rect stream
delivered 2.2 MB/s at 17-18 fps (the link is the limit), H.264 16.6 fps at
25 ms per frame, 412 kB/s, 53% CPU. Checks on the received streams: 1837 rect packets,
all JPEGs complete, 1280x1024; 263 H.264 access units, IDR first, Constrained Baseline,
ffmpeg decodes all of them.

Decode only (`USBKVM_REPLAY_SPEED=max USBKVM_REPLAY_ONCE=1`, no viewer, the
pass timed until the decoder is flushed, hash excluded; first run of each pair
after the recording was in the page cache):

| Workers | Pass | MB/s | Anonymous RSS |
|-|-|-|-|
| 0 | 1.54 s | 25.7 | 17 MB |
| 1 | 1.53 s | 25.9 | 23 MB |
| 2 | 0.88 s | 45.0 | 22-24 MB |
| 3 | 0.65 s | 60.9 | 27 MB |

## Rust daemon, live on Windows (2026-11-25, `master` e8f5abb)

Deployed after a Windows reboot with `cargo xtask deploy` (one re-plug). Windows
took the display at 1600x900; keyboard, absolute mouse, screenshots and the
web UI work. Windows stayed on the lock screen, so only light loads were
measured (H.264 stream, 20 s):

| Load | USB | Published | H.264 | usbkvm CPU (1 core = 100%) | RSS max |
|-|-|-|-|-|-|
| Idle lock screen | 0 kB/s | 0 fps | 1 fps | 0.1% | 71 MB |
| Cursor moving over the lock screen | 3 kB/s | 17.5 fps | 10.3 fps at 30.5 ms | 3.5% | 71 MB |

## Rust daemon, live on Windows, unlocked desktop (2026-11-25 night, `master` 2d736f1)

Deployed after a Windows reboot with `cargo xtask deploy` (one re-plug). Windows
extends the desktop onto the UsbKVM display at 1600x900 (third screen, next to
the laptop panel and a JetKVM on HDMI). Bench page full screen on that display
in a kiosk Chrome window, opened and switched between modes with UsbKVM's own
keyboard. MSI on AC power, Pi on root port 2 of the MSI's Intel USB 3.1 xHCI
controller, no hub, link `high-speed`. Viewer: `curl` on the Mac over Wi-Fi,
one encoder at a time, 20 s each (rows `live-*` of
`bench-live.csv`). usbkvm CPU: 1 core = 100%.

| Workload | Encoder | fps to viewer | Encode | To viewer | Pi CPU (4 cores) | usbkvm CPU |
|-|-|-|-|-|-|-|
| Idle (HUD clock) | H.264 | 1.7 | 26 ms | 25 kB/s | 9% | 35% |
| | JPEG q80 4:2:0 | 1.5 | 2.4 ms | 15 kB/s | 9% | 34% |
| | JPEG q60 4:2:0 | 1.7 | 1.2 ms | 12 kB/s | 9% | 34% |
| | JPEG q90 4:2:0 | 1.7 | 1.3 ms | 20 kB/s | 9% | 34% |
| | JPEG q90 4:4:4 | 1.6 | 1.5 ms | 30 kB/s | 9% | 34% |
| Scroll (USB in 39-40 MB/s) | H.264 | 31.4 | 27 ms | 786 kB/s | 68% | 248% |
| | JPEG q80 4:2:0 | 7.0 | 32 ms | 3.9 MB/s | 43% | 165% |
| | JPEG q60 4:2:0 | 7.0 | 28 ms | 3.8 MB/s | 43% | 165% |
| | JPEG q90 4:2:0 | 5.0 | 35 ms | 4.0 MB/s | 42% | 163% |
| | JPEG q90 4:4:4 | 6.8 | 65 ms | 3.9 MB/s | 57% | 202% |
| Terminal (USB in 4-6 MB/s) | H.264 | 7.3 | 24 ms | 91 kB/s | 14% | 52% |
| | JPEG q80 4:2:0 | 8.4 | 21 ms | 1.2 MB/s | 21% | 71% |
| | JPEG q60 4:2:0 | 7.7 | 20 ms | 822 kB/s | 19% | 65% |
| | JPEG q90 4:2:0 | 7.5 | 23 ms | 1.5 MB/s | 21% | 70% |
| | JPEG q90 4:4:4 | 7.7 | 46 ms | 2.5 MB/s | 28% | 87% |
| Motion (USB in 41-42 MB/s) | H.264 | 28.8 | 28 ms | 728 kB/s | 67% | 241% |
| | JPEG q80 4:2:0 | 17.6 | 40 ms | 1.1 MB/s | 69% | 251% |
| | JPEG q60 4:2:0 | 18.0 | 39 ms | 831 kB/s | 68% | 252% |
| | JPEG q90 4:2:0 | 17.0 | 42 ms | 1.6 MB/s | 71% | 253% |
| | JPEG q90 4:4:4 | 10.3 | 80 ms | 1.4 MB/s | 68% | 246% |

Defaults, from this table: H.264 stays on (4-4.5x the JPEG frame rate in
scroll at a fifth of the traffic). For the JPEG fallback, q80 4:2:0 from YUV
stays: over Wi-Fi the link (about 4 MB/s) limits scroll for every JPEG
setting, q60 gives the same frame rates with 25-30% less traffic in terminal
and motion but softer text (also in agent screenshots), q90 and 4:4:4 cost
encode time and frames.

Other results:

- Keyboard to the change visible in the Pi's framebuffer (a key that flips the
  whole test page black and white, 15 samples): median 205 ms (min 186, p90 230, max 308), with an 87 ms
  screenshot round trip of polling.
- Power on this port: `get_throttled` 0x0 after every run, Pi up to 74 C in
  motion.
- Memory: with glibc's default dynamic mmap threshold, usbkvm's anonymous RSS went
  from 53 MB after start to about 94 MB after viewers with every encoder setting and
  stayed there (encoder groups are freed, `video/src/rects.rs`; the buffers stay on
  the heap). See the next section for the fix.
- Terminal reaches the viewer at 7-8 fps because that is how often the framebuffer
  changes: the publisher diffs 49-59 times per second (`FPS`, `frames_copied`) but
  only 8 of them find changes (`seq` of `/api/agent/v1/info`, `update_count`), with
  the page drawing at 60 fps on the target, USB in at 6-9 MB/s and the Pi idle. The
  limit is Windows' DisplayLink driver for this content.
- Decoder parity after the Fill16 byte swap: the recording's framebuffer
  SHA-256 is still `009A284BC921B943` (sequential and 3 workers).

## Rust daemon after the live runs (2026-11-25 night, `master` 2d736f1 + unit changes)

Displays duplicated (panel, a JetKVM on HDMI and UsbKVM; Windows scales its
1920x1080 desktop to UsbKVM's 1600x900), so these rows (`arena2-*`, `mmap128k-*`) are
not comparable with the extended-mode `live-*` rows above.

- Absolute mouse: Windows maps UsbKVM's absolute pointer to the main display. With the
  desktop extended and the laptop panel as main display, a click at the centre of the
  UsbKVM screen landed at the centre of the panel. Duplicated (or with UsbKVM as the
  main display) it lands where it should. Keyboard and screenshots work either way.
- MCP server (`tools/usbkvm-mcp`) over stdio against the live target: `info`,
  `screenshot`, `key`, `type_text`, `click`, `act`, `wait_for_change` and `scroll`
  all work.
- Memory: `MALLOC_ARENA_MAX=2` did not help live (95 MB after the same runs).
  `MALLOC_MMAP_THRESHOLD_=131072` (fixed threshold: buffers of 128 KB or more are
  mapped and given back when freed) did. Replay with five JPEG settings: 44 MB settled
  without it, 20 MB with it. Live, scroll and motion with all six encoders:

  | | Anonymous RSS after start | after the runs | at rest after | RSS max | daemon CPU, H.264 scroll / motion | H.264 fps scroll / motion |
  |-|-|-|-|-|-|-|
  | default threshold (`arena2-*`) | 52 MB | 99 MB | 95 MB | 113 MB | 264% / 295% | 29.4 / 24.6 |
  | fixed 128 KB (`mmap128k-*`) | 37 MB | 41 MB | 37 MB | 59 MB | 292% / 314% | 28.8 / 24.0 |

  The fixed threshold costs 6-15% more daemon CPU for the same frames; it is set in
  `systemd/usbkvm.service`.
- Host reboots: on every Windows restart the Pi's dwc2 controller wedged (details and
  recovery in `ARCHITECTURE.md`, "Host reboots"). With
  `systemd/usbkvm-recover.timer` the Pi reboots itself about 30 s after the host gave
  up and Windows enumerates it again: lock screen back on UsbKVM about 2 minutes after
  the wedge (tested three times; the first version of the timer rebound the dwc2
  driver, which worked once and oopsed the kernel the second time, and a `%s` in the
  unit was a systemd specifier until it became `%%s`). The last test also covered
  `cargo xtask deploy --no-restart`: after the timer's reboot the daemon ran the installed
  binary with the unit's environment. A fourth restart hung the Pi in that reboot
  (it went through the normal shutdown, whose `ExecStop` unbinds the gadget from the
  wedged controller) until it was re-plugged by hand; the timer now reboots with
  `--force --force` after a `sync`, and `systemd/usbkvm-watchdog.conf` keeps the
  hardware watchdog armed (30 s) so a hang resets the Pi.
- Boot of the Rust daemon (Pi rebooted with Windows running, times from the kernel
  and journal clocks): usbkvm started
  13.7 s and USB enumerated 15.5 s after the kernel started, 25.0 s after the reboot
  command; ping and HTTPS at 41 s, SSH at 43 s.
- Temperature: after 4 minutes of motion with every encoder the Pi reached 78 C and
  `get_throttled` showed 0x20000 (ARM frequency capped once; no under-voltage bits).
- USB port: the MSI Modern 14 B10MW has two USB-A 2.0 ports and one USB-C 3.2 port
  (MSI's specification); Windows places the Pi on root port HS02 next to the JetKVM on
  HS01, the two external USB-A ports, so every number above is from a USB 2.0 port:
  `high-speed`, 39-42 MB/s in from Windows (near the practical USB 2.0 bulk limit) and
  no under-voltage at full load. A 3.x port could only add power headroom, which this
  port does not need; the Pi is USB 2.0 only.

## Re-plugs in one Windows boot (2026-11-26, `master` 04746e8 and 137d904)

Windows booted at 17:36; the Pi's controller wedged and `usbkvm-recover` rebooted it
(first plug about 17:39). Then five service restarts with `cargo xtask deploy` in the same
Windows boot, at 17:41, 18:22, 18:26, 18:32 and 19:03: each time the UDC was "not attached"
for 1-3 s, Windows enabled the display within 3 s and the desktop kept arriving. No
dwc2 warnings or USB read errors, and 6-17 free 2 MiB blocks throughout. The failures
behind the old "one re-plug per boot" rule were 8 surprise removals in 7 minutes on
2026-11-24 (then a forced power-off), and a second gadget plugged in; so `cargo xtask
deploy` now only keeps 5 minutes between restarts.

## Idle power (2026-11-29 night)

Windows idle, no viewer, Pi on the MSI as above, no heatsink, about the same room
temperature for both rows. Before: Raspberry Pi OS defaults. After: `usbkvm-cpufreq.service`
(ondemand `sampling_down_factor` 1 instead of 50), `dtoverlay=disable-bt` with
`bluetooth.service` disabled, analog audio, camera and display probing off.

| | Time at 600 MHz / 1 GHz | Temperature | usbkvm CPU |
|-|-|-|-|
| Before (68 s window) | 52% / 48% | 49.4-51.0 C | ~0% |
| After (540 s window, from 10 min after boot) | 97% / 1.3% | 49.4 C falling to 45.1 C | ~0% |

The 1 GHz time came from `usbkvm-recover.timer`: every 10 s starting its check is a short
burst, and the governor held the top clock for 50 x 100 ms after each one. Wi-Fi power
save was already on (`brcmf_cfg80211_set_power_mgmt: power save enabled`). After the
change the USB device enumerated, Windows took the display, `/dev/video11` encoded H.264
and the hardware watchdog was armed; `get_throttled` 0x0.

## H.264 over WebRTC next to a JetKVM (2026-11-29 night)

The viewer gets H.264 over WebRTC on the plain HTTP page (before, plain HTTP meant JPEG).
Same MSI, Windows 11 unlocked, displays duplicated: panel and JetKVM on HDMI at 1920x1080,
UsbKVM at 1600x900. Viewers: headless Chrome on the Mac over Wi-Fi, one at a time. Load: a
full-screen test page in Chrome on the MSI (a key flips it black and white; `s` scrolls
monospace text 4 px per frame, `m` moves 80 coloured bars). Frame rates and traffic from
the viewers (`getStats` for WebRTC, the viewer's counters for JPEG); `buffer` is Chrome's
jitter buffer delay per frame; usbkvm CPU from `top` (1 core = 100%).

Key to change in the browser: the page waits on the centre pixel, the script presses `t`
through UsbKVM's agent API (the same trigger for all three), 20 samples, first one excluded
(it also sets up the decoder):

| Viewer | Median | p90 | Min |
|-|-|-|-|
| JetKVM (HDMI, H.265) | 136 ms | 148 ms | 122 ms |
| UsbKVM, H.264 over WebRTC | 193 ms | 290 ms | 177 ms |
| UsbKVM, JPEG rects | 221 ms | 299 ms | 194 ms |

| Load | Viewer | fps | Traffic | Buffer | usbkvm CPU |
|-|-|-|-|-|-|
| Scroll | JetKVM | 60 | 290-430 kB/s | 3 ms | |
| | UsbKVM H.264 | 26-29 | 0.6-1.0 MB/s | 10-17 ms | 285% |
| | UsbKVM JPEG | about 7 (frames) | 1.9-2.6 MB/s | | 237% |
| Motion | JetKVM | 60 | 520 kB/s | 4-5 ms | |
| | UsbKVM H.264 | 22-25 | 0.72-0.82 MB/s | 19-26 ms | 308% |
| | UsbKVM JPEG | 14-16 images/s | 2.0-2.3 MB/s | | 330% |
| Still | JetKVM | 60 | 7 kB/s | 1 ms | |
| | UsbKVM H.264 | 1 | under 1 kB/s | 0 ms | under 1% |

Before playout delay 0 was negotiated (str0m leaves the extension out of its defaults),
Chrome buffered 50-90 ms per frame; without the once-a-second frame on a still screen it
asked for a keyframe every 3 s. The rest of UsbKVM's gap to the JetKVM is the DisplayLink
path (Windows' driver, USB 2.0, the Pi's decoder at 240-330% CPU under these loads), not the
stream: the JetKVM gets every frame by HDMI.

A build with LLVM's `cortex-a53` crypto features died with SIGILL on the first WebRTC
session (the Pi's A53 has no ARMv8 crypto extension); systemd restarted it twice within
2 s, each time re-plugging the USB device, and about 20 minutes and two deploys later
Windows stopped repainting (cursor alive, keyboard input queued) for about 5 minutes,
then recovered by itself.
