//! Mouse logic without the DOM: positions on the remote screen, movement of the relative
//! mouse, wheel notches and joining the moves that wait for a request.

use std::collections::BTreeSet;

use usbkvm_api::{PointerEventItem, PointerType};

use crate::input_queue::Input;

/// The largest movement of one relative mouse report, per axis.
const MAX_STEP: i32 = 127;

impl Input for PointerEventItem {
    /// Buttons as in `MouseEvent.button`.
    fn changes(&self) -> Vec<(u8, bool)> {
        [(0, self.left), (1, self.middle), (2, self.right)].into_iter().filter_map(|(button, state)| Some((button, state?))).collect()
    }

    fn release(buttons: &BTreeSet<u8>, _: &BTreeSet<u8>) -> Vec<Self> {
        let up = |button| buttons.contains(&button).then_some(false);
        if buttons.is_empty() { Vec::new() } else { vec![Self { left: up(0), middle: up(1), right: up(2), ..Default::default() }] }
    }
}

/// The remote pixel under the pointer: `offset` CSS pixels from the start of an image shown
/// `shown` CSS pixels long, of `pixels` remote pixels. Beyond the image, its nearest edge.
pub fn pixel_at(offset: f64, shown: f64, pixels: u32) -> f64 {
    // The middle of the CSS pixel, so that a scaled image reaches its last row and column.
    clamp_to_screen(((offset + 0.5) / shown * f64::from(pixels)).floor(), pixels)
}

pub fn clamp_to_screen(position: f64, pixels: u32) -> f64 {
    position.clamp(0.0, f64::from(pixels.max(1) - 1))
}

/// A movement of the relative mouse, in steps its reports can carry.
pub fn relative_moves(mut dx: i32, mut dy: i32) -> Vec<PointerEventItem> {
    let mut events = Vec::new();
    while dx != 0 || dy != 0 {
        let (x, y) = (dx.clamp(-MAX_STEP, MAX_STEP), dy.clamp(-MAX_STEP, MAX_STEP));
        dx -= x;
        dy -= y;
        events.push(PointerEventItem { x: Some(x as i16), y: Some(y as i16), ..Default::default() });
    }
    events
}

/// Joins two moves in a row in `last`: relative ones add up while they fit one report, and an
/// absolute one replaces the one before, unless a button is `pressed`: the path of a drag counts.
pub fn merge_moves(kind: PointerType, last: &mut PointerEventItem, next: &PointerEventItem, pressed: bool) -> bool {
    let position = |e: &PointerEventItem| {
        let only_moves = PointerEventItem { x: None, y: None, ..e.clone() } == PointerEventItem::default();
        e.x.zip(e.y).filter(|_| only_moves)
    };
    let (Some((x0, y0)), Some((x1, y1))) = (position(last), position(next)) else { return false };
    let (x, y) = match kind {
        PointerType::BootMouse => (x0 + x1, y0 + y1),
        PointerType::AbsoluteMouse => (x1, y1),
    };
    let fits = match kind {
        PointerType::BootMouse => i32::from(x.abs().max(y.abs())) <= MAX_STEP,
        PointerType::AbsoluteMouse => !pressed,
    };
    if fits {
        (last.x, last.y) = (Some(x), Some(y));
    }
    fits
}

/// Turns wheel events into notches. A mouse wheel gives about 100 pixels a notch, a trackpad
/// many small steps: the first event of a gesture scrolls at once, the rest add up.
#[derive(Clone, Copy, Default)]
pub struct Wheel {
    /// Pixels not sent yet, down positive.
    rest: f64,
    last_time: f64,
    down: bool,
}

impl Wheel {
    const NOTCH: f64 = 100.0;
    /// Without wheel input for this long, the next event starts a new gesture.
    const GESTURE_END_MS: f64 = 150.0;

    /// The notches (up positive) to send for a `WheelEvent` with this `deltaY` and
    /// `deltaMode`, at `now` ms.
    pub fn notches(&mut self, delta: f64, mode: u32, now: f64) -> i8 {
        if delta == 0.0 || delta.is_nan() {
            return 0;
        }
        let pixels = match mode {
            // Three lines, or one page, is a notch.
            1 => delta * Self::NOTCH / 3.0,
            2 => delta * Self::NOTCH,
            _ => delta,
        };
        let down = pixels > 0.0;
        if now - self.last_time >= Self::GESTURE_END_MS || down != self.down {
            self.rest = pixels.signum() * pixels.abs().max(Self::NOTCH);
        } else {
            self.rest += pixels;
        }
        (self.last_time, self.down) = (now, down);
        let notches = (self.rest / Self::NOTCH).trunc();
        self.rest -= notches * Self::NOTCH;
        -notches.clamp(-127.0, 127.0) as i8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(x: i16, y: i16) -> PointerEventItem {
        PointerEventItem { x: Some(x), y: Some(y), ..Default::default() }
    }

    #[test]
    fn positions_reach_every_edge_of_a_scaled_image() {
        // 1:1, scaled down and scaled up.
        for (shown, pixels) in [(1920.0, 1920), (1280.0, 1920), (390.0, 1920), (2560.0, 1920)] {
            assert_eq!(pixel_at(0.0, shown, pixels), if shown < 1000.0 { 2.0 } else { 0.0 });
            assert_eq!(pixel_at(shown - 1.0, shown, pixels), if shown < 1000.0 { 1917.0 } else { 1919.0 });
        }
        assert_eq!(pixel_at(7.0, 1920.0, 1920), 7.0);
        // Released outside the image: its nearest edge.
        assert_eq!(pixel_at(-30.0, 1280.0, 1920), 0.0);
        assert_eq!(pixel_at(5000.0, 1280.0, 1920), 1919.0);
        assert_eq!(pixel_at(3.0, 0.0, 1920), 1919.0);
        assert_eq!(clamp_to_screen(5494.0, 1920), 1919.0);
        assert_eq!(clamp_to_screen(-1.0, 0), 0.0);
    }

    #[test]
    fn fast_relative_movement_is_split_not_cut() {
        let steps = relative_moves(300, -200);
        assert_eq!(steps, [moved(127, -127), moved(127, -73), moved(46, 0)]);
        assert!(relative_moves(0, 0).is_empty());
    }

    #[test]
    fn relative_moves_are_merged_within_range() {
        let mut last = moved(100, 0);
        assert!(merge_moves(PointerType::BootMouse, &mut last, &moved(20, 5), true));
        assert_eq!(last, moved(120, 5));
        assert!(!merge_moves(PointerType::BootMouse, &mut last, &moved(10, 0), false));
        assert_eq!(last, moved(120, 5));
    }

    #[test]
    fn only_plain_moves_are_merged() {
        let click = PointerEventItem { left: Some(true), ..moved(1, 1) };
        let wheel = PointerEventItem { wheel: Some(1), ..moved(1, 1) };
        for other in [click, wheel] {
            assert!(!merge_moves(PointerType::AbsoluteMouse, &mut other.clone(), &moved(2, 2), false));
            assert!(!merge_moves(PointerType::AbsoluteMouse, &mut moved(2, 2), &other, false));
        }
        assert!(!merge_moves(PointerType::AbsoluteMouse, &mut moved(1, 1), &moved(2, 2), true));
    }

    /// The notches sent for (milliseconds, deltaY) events in one delta mode.
    fn scroll(mode: u32, events: impl IntoIterator<Item = (f64, f64)>) -> Vec<i8> {
        let mut wheel = Wheel::default();
        events.into_iter().map(|(time, delta)| wheel.notches(delta, mode, 1000.0 + time)).filter(|n| *n != 0).collect()
    }

    #[test]
    fn a_mouse_wheel_sends_its_notches() {
        assert_eq!(scroll(0, [(0.0, 100.0), (16.0, 100.0), (32.0, 100.0)]), [-1, -1, -1]);
        assert_eq!(scroll(0, [(0.0, -300.0)]), [3]);
        // Lines and pages (Firefox, and Windows set to scroll by the screen).
        assert_eq!(scroll(1, [(0.0, 3.0), (16.0, 3.0)]), [-1, -1]);
        assert_eq!(scroll(2, [(0.0, -1.0), (16.0, -1.0)]), [1, 1]);
    }

    #[test]
    fn a_slow_or_reversed_wheel_always_scrolls() {
        assert_eq!(scroll(0, [(0.0, 4.0), (200.0, 4.0), (400.0, 4.0)]), [-1, -1, -1]);
        assert_eq!(scroll(0, [(0.0, 4.0), (16.0, -4.0)]), [-1, 1]);
    }

    #[test]
    fn a_trackpad_swipe_adds_up() {
        let swipe = (0..36).map(|i| (f64::from(i) * 16.0, 12.0));
        assert_eq!(scroll(0, swipe).len(), 5);
        // A horizontal swipe scrolls nothing and does not end the gesture.
        assert!(scroll(0, (0..30).map(|i| (f64::from(i) * 16.0, 0.0))).is_empty());
    }
}
