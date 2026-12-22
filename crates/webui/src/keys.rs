//! Keyboard logic without the DOM: `KeyboardEvent.code`/`key` to HID usages, the keyboard
//! layouts (`crates/webui/static/kvm/kbd/*.json`, from kbdlayout.info) and text to key sequences.
//!
//! Text is handled in UTF-16 code units, as the browser gives it: unsupported positions
//! are UTF-16 indices.

use std::collections::{BTreeSet, HashMap};

use usbkvm_api::KeyEvent;

use crate::input_queue::Input;

/// HID usage of the Enter key.
pub const ENTER: u8 = 40;
pub const BACKSPACE: u8 = 42;
const CAPS_LOCK: u8 = 57;
/// HID usages of the eight modifiers, Left Control to Right GUI.
pub const MODIFIER_USAGES: [u8; 8] = [224, 225, 226, 227, 228, 229, 230, 231];
const CONTROL_LEFT: u8 = 224;
const META_LEFT: u8 = 227;
const META_RIGHT: u8 = 231;

impl Input for KeyEvent {
    fn changes(&self) -> Vec<(u8, bool)> {
        vec![(self.scan_code, self.is_down)]
    }

    fn release(keys: &BTreeSet<u8>, held: &BTreeSet<u8>) -> Vec<Self> {
        release_keys(keys, held)
    }
}

/// HID usage for a `KeyboardEvent.code` or `KeyboardEvent.key` name, 0 when there is none.
///
/// - <https://developer.mozilla.org/en-US/docs/Web/API/UI_Events/Keyboard_event_code_values>
/// - <https://aeb.win.tue.nl/linux/kbd/scancodes-14.html>
fn usage(name: &str) -> u8 {
    match name {
        "AltLeft" => 226,         // Left Alt
        "AltRight" => 230,        // Right Alt
        "ArrowDown" => 81,        // Down Arrow
        "ArrowLeft" => 80,        // Left Arrow
        "ArrowRight" => 79,       // Right Arrow
        "ArrowUp" => 82,          // Up Arrow
        "AudioVolumeDown" => 129, // Volume Down
        "AudioVolumeMute" => 127, // Mute
        "AudioVolumeUp" => 128,   // Volume Up
        "Backquote" => 53,        // `
        "Backslash" => 49,        // \
        "Backspace" => BACKSPACE, // Backspace
        "BracketLeft" => 47,      // [
        "BracketRight" => 48,     // ]
        "CapsLock" => CAPS_LOCK,  // Caps Lock
        "Comma" => 54,            // ,
        "ContextMenu" => 118,     // Menu
        "ControlLeft" => 224,     // Left Ctrl
        "ControlRight" => 228,    // Right Ctrl
        "Delete" => 76,           // Delete
        "Digit0" => 39,           // 0
        "Digit1" => 30,           // 1
        "Digit2" => 31,           // 2
        "Digit3" => 32,           // 3
        "Digit4" => 33,           // 4
        "Digit5" => 34,           // 5
        "Digit6" => 35,           // 6
        "Digit7" => 36,           // 7
        "Digit8" => 37,           // 8
        "Digit9" => 38,           // 9
        "Equal" => 46,            // =
        "End" => 77,              // End
        "Enter" => 40,            // Enter
        "Escape" => 41,           // Esc
        "F1" => 58,               // F1
        "F2" => 59,               // F2
        "F3" => 60,               // F3
        "F4" => 61,               // F4
        "F5" => 62,               // F5
        "F6" => 63,               // F6
        "F7" => 64,               // F7
        "F8" => 65,               // F8
        "F9" => 66,               // F9
        "F10" => 67,              // F10
        "F11" => 68,              // F11
        "F12" => 69,              // F12
        "F13" => 104,             // F13
        "F14" => 105,             // F14
        "F15" => 106,             // F15
        "F16" => 107,             // F16
        "F17" => 108,             // F17
        "F18" => 109,             // F18
        "F19" => 110,             // F19
        "F20" => 111,             // F20
        "F21" => 112,             // F21
        "F22" => 113,             // F22
        "F23" => 114,             // F23
        "F24" => 115,             // F24
        "Home" => 74,             // Home
        "Insert" => 73,           // Insert
        "IntlBackslash" => 100,   // ...
        "IntlRo" => 135,          // International1 (ABNT /? key, JIS ro)
        "IntlYen" => 137,         // International3 (JIS yen)
        "KeyA" => 4,              // a
        "KeyB" => 5,              // b
        "KeyC" => 6,              // c
        "KeyD" => 7,              // d
        "KeyE" => 8,              // e
        "KeyF" => 9,              // f
        "KeyG" => 10,             // g
        "KeyH" => 11,             // h
        "KeyI" => 12,             // i
        "KeyJ" => 13,             // j
        "KeyK" => 14,             // k
        "KeyL" => 15,             // l
        "KeyM" => 16,             // m
        "KeyN" => 17,             // n
        "KeyO" => 18,             // o
        "KeyP" => 19,             // p
        "KeyQ" => 20,             // q
        "KeyR" => 21,             // r
        "KeyS" => 22,             // s
        "KeyT" => 23,             // t
        "KeyU" => 24,             // u
        "KeyV" => 25,             // v
        "KeyW" => 26,             // w
        "KeyX" => 27,             // x
        "KeyY" => 28,             // y
        "KeyZ" => 29,             // z
        "MetaLeft" => 227,        // Left GUI
        "MetaRight" => 231,       // Right GUI
        "Minus" => 45,            // -
        "NumLock" => 83,          // Num Lock
        "Numpad0" => 98,          // Keypad 0
        "Numpad1" => 89,          // Keypad 1
        "Numpad2" => 90,          // Keypad 2
        "Numpad3" => 91,          // Keypad 3
        "Numpad4" => 92,          // Keypad 4
        "Numpad5" => 93,          // Keypad 5
        "Numpad6" => 94,          // Keypad 6
        "Numpad7" => 95,          // Keypad 7
        "Numpad8" => 96,          // Keypad 8
        "Numpad9" => 97,          // Keypad 9
        "NumpadAdd" => 87,        // Keypad +
        "NumpadComma" => 133,     // Keypad ,
        "NumpadDecimal" => 99,    // Keypad .
        "NumpadDivide" => 84,     // Keypad /
        "NumpadEnter" => 88,      // Keypad Enter
        "NumpadEqual" => 103,     // Keypad =
        "NumpadMultiply" => 85,   // Keypad *
        "NumpadSubtract" => 86,   // Keypad -
        "Quote" => 52,            // '
        "PageDown" => 78,         // Page Down
        "PageUp" => 75,           // Page Up
        "Pause" => 72,            // Pause Break
        "Period" => 55,           // .
        "PrintScreen" => 70,      // Print Screen
        "ScrollLock" => 71,       // Scroll Lock
        "Semicolon" => 51,        // ;
        "ShiftLeft" => 225,       // Left Shift
        "ShiftRight" => 229,      // Right Shift
        "Slash" => 56,            // /
        "Space" => 44,            // Spacebar
        "Tab" => 43,              // Tab
        "OSLeft" => 227,          // Left GUI
        "OSRight" => 231,         // Right GUI
        "VolumeDown" => 129,      // Volume Down
        "VolumeMute" => 127,      // Mute
        "VolumeUp" => 128,        // Volume Up
        "Again" => 121,           // Again
        "Alt" => 226,             // Left Alt
        "AltGraph" => 230,        // Right Alt
        "Cancel" => 155,          // Cancel
        "Clear" => 156,           // Clear
        "Control" => 224,         // Left Control
        "Copy" => 124,            // Copy
        "Cut" => 123,             // Cut
        "Execute" => 116,         // Execute
        "Find" => 126,            // Find
        "Help" => 117,            // Help
        "Meta" => 227,            // Left GUI
        "Paste" => 125,           // Paste
        "Redo" => 121,            // Again
        "Select" => 119,          // Select
        "Shift" => 225,           // Left Shift
        "Super" => 227,           // Left GUI
        "Undo" => 122,            // Undo
        " " => 44,                // Spacebar
        _ => 0,
    }
}

/// The HID usage of a key: by `code`, else by `key`, else 0.
pub fn js_key_to_hid(code: &str, key: &str) -> u8 {
    let by_code = if code.is_empty() { 0 } else { usage(code) };
    if by_code != 0 || key.is_empty() { by_code } else { usage(key) }
}

/// Keys that produce no character: with the phone keyboard open they are still sent as
/// key presses.
fn is_non_char_key(name: &str) -> bool {
    matches!(
        name,
        // KeyboardEvent.code
        "AltLeft" | "AltRight" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "ArrowUp" | "AudioVolumeDown" | "AudioVolumeMute"
            | "AudioVolumeUp" | "CapsLock" | "ContextMenu" | "ControlLeft" | "ControlRight" | "Delete" | "End" | "Escape" | "Home" | "Insert"
            | "MetaLeft" | "MetaRight" | "NumLock" | "PageDown" | "PageUp" | "Pause" | "PrintScreen" | "ScrollLock" | "Tab"
            // KeyboardEvent.code (compatibility)
            | "OSLeft" | "OSRight" | "VolumeDown" | "VolumeMute" | "VolumeUp"
            // KeyboardEvent.key
            | "Alt" | "AltGraph" | "Control" | "Meta" | "Super"
    ) || name
        .strip_prefix('F')
        .filter(|n| !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=24).contains(&n))
}

/// A key event that is sent as a key press even while the phone keyboard types characters.
pub fn is_non_char_input(ctrl_alt_or_meta: bool, code: &str, key: &str) -> bool {
    ctrl_alt_or_meta || is_non_char_key(if code.is_empty() { key } else { code })
}

/// The layouts of the layout menu (id, name), from <https://kbdlayout.info/>
/// (`cargo xtask kbd-download`, then `cargo xtask kbd-convert`): together they cover about 90% of computer users.
pub const KEYBOARD_LAYOUTS: &[(&str, &str)] = &[
    ("kbdus", "US"),
    ("kbdusx", "United States-International"),
    ("kbdla", "Latin American"),
    ("kbdsp", "Spanish"),
    ("kbdbr", "Portuguese (Brazil ABNT)"),
    ("kbduk", "United Kingdom"),
    ("kbdgr", "German"),
    ("kbdfr", "French (Legacy, AZERTY)"),
    ("kbdjpn", "Japanese"),
    ("kbdru", "Russian"),
];

/// The steps that type one character: each step is a chord of HID usages held together,
/// pressed one after the other (dead keys take several steps).
pub type Steps = Vec<Vec<u8>>;

/// A keyboard layout file (`/kvm/kbd/<id>.json`): each character (or two-unit sequence) to
/// the steps that type it.
#[derive(Debug, Clone)]
pub struct KeyboardLayout {
    steps: HashMap<String, Steps>,
}

impl KeyboardLayout {
    /// Parses a layout file; one without characters is invalid.
    pub fn parse(json: &str) -> Result<Self, String> {
        let steps: HashMap<String, Steps> = serde_json::from_str(json).map_err(|_| "Invalid layout".to_string())?;
        if steps.is_empty() {
            return Err("Invalid layout".into());
        }
        Ok(Self { steps })
    }

    fn lookup(&self, units: &[u16]) -> Option<&Steps> {
        String::from_utf16(units).ok().and_then(|s| self.steps.get(&s))
    }
}

/// Key steps typing `text` (UTF-16) in `layout`. A two-unit sequence in the layout
/// wins over its first unit; `\n` is Enter. The indices of what the layout cannot type go
/// to `unsupported`.
pub fn hid_codes_from_text(text: &[u16], layout: &KeyboardLayout, unsupported: &mut Vec<usize>) -> Vec<Vec<u8>> {
    let mut codes = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let mut found: Option<Steps> = None;
        let mut two_units = false;
        if i + 1 < text.len()
            && let Some(steps) = layout.lookup(&text[i..i + 2])
        {
            found = Some(steps.clone());
            two_units = true;
        }
        if found.is_none() {
            found = match text[i] {
                0x0A => Some(vec![vec![ENTER]]),
                0x0D => None,
                unit => layout.lookup(&[unit]).cloned(),
            };
        }
        match found {
            Some(steps) => codes.extend(steps),
            None => unsupported.push(i),
        }
        i += if two_units { 2 } else { 1 };
    }
    codes
}

/// `codes` in `layout`, as they have to be pressed to type the same while Caps Lock is on.
pub fn for_caps_lock(mut codes: Vec<Vec<u8>>, layout: &str, caps_lock: bool) -> Vec<Vec<u8>> {
    if caps_lock {
        codes.iter_mut().for_each(|chord| usbkvm_api::undo_caps_lock(layout, chord));
    }
    codes
}

/// The HID usage of a key event; a key without `code` (some phone keyboards) is looked up
/// as a character in `layout`.
pub fn hid_code_from_key_event(code: &str, key: &str, layout: Option<&KeyboardLayout>) -> u8 {
    let usage = js_key_to_hid(code, key);
    if usage == 0
        && code.is_empty()
        && let Some(layout) = layout
    {
        let units: Vec<u16> = key.encode_utf16().collect();
        if units.len() == 1
            && let [one] = hid_codes_from_text(&units, layout, &mut Vec::new()).as_slice()
            && let [single] = one.as_slice()
        {
            return *single;
        }
    }
    usage
}

/// The events for a key event of the keyboard, while the user has `pressed` down. macOS browsers
/// send no keyup for a key released while Cmd is down, and report Caps Lock as a state (keydown
/// when it turns on, keyup when it turns off), so there these keys are pressed and released at
/// once, and Cmd going up releases what was pressed before it.
pub fn key_events(is_mac: bool, meta: bool, scan_code: u8, is_down: bool, pressed: &BTreeSet<u8>) -> Vec<KeyEvent> {
    let modifier = MODIFIER_USAGES.contains(&scan_code);
    if is_mac && (scan_code == CAPS_LOCK || (meta && is_down && !modifier)) {
        return codes_to_events(&[vec![scan_code]]);
    }
    let mut events = Vec::new();
    if is_mac && !is_down && matches!(scan_code, META_LEFT | META_RIGHT) {
        events.extend(pressed.iter().filter(|usage| !MODIFIER_USAGES.contains(usage)).map(|&scan_code| KeyEvent { scan_code, is_down: false, delay: None }));
    }
    events.push(KeyEvent { scan_code, is_down, delay: None });
    events
}

/// Whether `events` leave other modifiers held than those in `pressed` (a chord that presses and
/// releases its own does not).
pub fn changes_modifiers(events: &[KeyEvent], pressed: &BTreeSet<u8>) -> bool {
    MODIFIER_USAGES.iter().any(|&usage| {
        let last = events.iter().rev().find(|event| event.scan_code == usage);
        last.is_some_and(|event| event.is_down != pressed.contains(&usage))
    })
}

/// Releases `keys`, some or all of the `held` ones. Alt or Win released alone opens the menu
/// bar or Start; a Ctrl tap first prevents it.
pub fn release_keys(keys: &BTreeSet<u8>, held: &BTreeSet<u8>) -> Vec<KeyEvent> {
    let mut events = Vec::new();
    if keys.iter().any(|usage| matches!(usage, 226 | 227 | 230 | 231)) && !held.iter().any(|usage| matches!(usage, 224 | 228)) {
        events.push(KeyEvent { scan_code: CONTROL_LEFT, is_down: true, delay: None });
        events.push(KeyEvent { scan_code: CONTROL_LEFT, is_down: false, delay: Some(30) });
    }
    events.extend(keys.iter().map(|&scan_code| KeyEvent { scan_code, is_down: false, delay: None }));
    events
}

/// Presses and releases for key combinations: each pressed in order and released in reverse.
pub fn codes_to_events(codes: &[Vec<u8>]) -> Vec<KeyEvent> {
    let mut events = Vec::new();
    for sequence in codes {
        events.extend(sequence.iter().map(|&scan_code| KeyEvent { scan_code, is_down: true, delay: None }));
        events.extend(sequence.iter().rev().map(|&scan_code| KeyEvent { scan_code, is_down: false, delay: None }));
    }
    events
}

/// Key events for a sequence like `ControlLeft+AltLeft+Delete` or `ControlLeft:toggle`:
/// groups separated by `,`, keys by `+`, each with an optional `:down`, `:up` or `:toggle`
/// (`toggle` presses a key that is up in `down_keys` and releases one that is down).
/// A combination leaves any already held modifiers in place unless explicitly instructed.
pub fn sequence_events(sequence: &str, down_keys: &BTreeSet<u8>, delay: Option<u8>) -> Result<Vec<KeyEvent>, String> {
    let mut events = Vec::new();
    for group in sequence.split(',') {
        let mut keys = Vec::new();
        for key in group.split('+') {
            let mut parts = key.split(':');
            let usage = js_key_to_hid(parts.next().unwrap_or(""), "");
            if key.is_empty() || usage == 0 {
                return Err("Invalid key sequence".into());
            }
            keys.push((usage, parts.next().unwrap_or("")));
        }
        if keys.len() > 1 {
            keys.retain(|(usage, arg)| !arg.is_empty() || !MODIFIER_USAGES.contains(usage) || !down_keys.contains(usage));
        }
        for &(scan_code, arg) in &keys {
            match arg {
                "" | "down" => events.push(KeyEvent { scan_code, is_down: true, delay }),
                "toggle" => events.push(KeyEvent { scan_code, is_down: !down_keys.contains(&scan_code), delay }),
                _ => {}
            }
        }
        for &(scan_code, arg) in keys.iter().rev() {
            if arg.is_empty() || arg == "up" {
                events.push(KeyEvent { scan_code, is_down: false, delay });
            }
        }
    }
    Ok(events)
}

/// The characters at the UTF-16 `indices` of `text`, whole (an emoji is two indices), each
/// once, separated by spaces.
pub fn characters_at(text: &[u16], indices: &[usize]) -> String {
    let is_high = |u: u16| (0xD800..=0xDBFF).contains(&u);
    let is_low = |u: u16| (0xDC00..=0xDFFF).contains(&u);
    let mut characters: Vec<String> = Vec::new();
    for &i in indices {
        let Some(&unit) = text.get(i) else { continue };
        if is_low(unit) && i > 0 && is_high(text[i - 1]) {
            continue;
        }
        let end = if is_high(unit) && text.get(i + 1).is_some_and(|&u| is_low(u)) { i + 2 } else { i + 1 };
        let character = String::from_utf16_lossy(&text[i..end]);
        if !characters.contains(&character) {
            characters.push(character);
        }
    }
    characters.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn layout(id: &str) -> KeyboardLayout {
        let path = format!("{}/static/kvm/kbd/{id}.json", env!("CARGO_MANIFEST_DIR"));
        KeyboardLayout::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn text_in_us_international_dead_keys_enter_unsupported() {
        let mut unsupported = Vec::new();
        let codes = hid_codes_from_text(&utf16("a'\n\u{1F600}"), &layout("kbdusx"), &mut unsupported);
        assert_eq!(codes[0], vec![4]);
        // The quote is a dead key: quote, then space.
        assert_eq!(codes[1..3], [vec![52], vec![44]]);
        assert_eq!(codes[3], vec![ENTER]);
        // The emoji is two UTF-16 units, neither typeable.
        assert_eq!(unsupported, vec![3, 4]);
        assert_eq!(characters_at(&utf16("a'\n\u{1F600}"), &unsupported), "\u{1F600}");
    }

    #[test]
    fn text_with_caps_lock_on() {
        let codes = hid_codes_from_text(&utf16("aA1\u{f1}\n"), &layout("kbdusx"), &mut Vec::new());
        assert_eq!(for_caps_lock(codes.clone(), "kbdusx", false), codes);
        let swapped = [vec![0xE1, 4], vec![4], vec![30], vec![0xE1, 0xE6, 17], vec![ENTER]];
        assert_eq!(for_caps_lock(codes, "kbdusx", true), swapped);
    }

    #[test]
    fn every_layout_parses_and_ships() {
        for (id, _) in KEYBOARD_LAYOUTS {
            layout(id);
        }
        let dir = format!("{}/static/kvm/kbd", env!("CARGO_MANIFEST_DIR"));
        let mut files: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        files.sort();
        let mut listed: Vec<String> = KEYBOARD_LAYOUTS.iter().map(|(id, _)| format!("{id}.json")).collect();
        listed.sort();
        assert_eq!(files, listed);
    }

    #[test]
    fn key_codes() {
        assert_eq!(js_key_to_hid("AudioVolumeMute", ""), 127);
        assert_eq!(js_key_to_hid("IntlRo", ""), 135);
        assert_eq!(js_key_to_hid("F24", ""), 115);
        assert_eq!(js_key_to_hid("", " "), 44);
        assert_eq!(js_key_to_hid("Unidentified", "Shift"), 225);
        assert_eq!(js_key_to_hid("Nope", "Nope"), 0);
    }

    #[test]
    fn non_char_keys() {
        assert!(is_non_char_input(false, "F1", ""));
        assert!(is_non_char_input(false, "F24", ""));
        assert!(!is_non_char_input(false, "F25", ""));
        assert!(!is_non_char_input(false, "F01", ""));
        assert!(!is_non_char_input(false, "KeyA", "a"));
        assert!(is_non_char_input(true, "KeyA", "a"));
        assert!(is_non_char_input(false, "", "Meta"));
        assert!(is_non_char_input(false, "Delete", "Delete"));
        assert!(!is_non_char_input(false, "Backspace", "Backspace"));
    }

    #[test]
    fn key_without_code_is_looked_up_in_the_layout() {
        let us = layout("kbdus");
        assert_eq!(hid_code_from_key_event("", "a", Some(&us)), 4);
        // Shift+1: two keys, so no single usage.
        assert_eq!(hid_code_from_key_event("", "!", Some(&us)), 0);
        assert_eq!(hid_code_from_key_event("KeyB", "x", Some(&us)), 5);
    }

    #[test]
    fn sequences() {
        let down = BTreeSet::from([224]);
        let events = sequence_events("ControlLeft+AltLeft+Delete", &BTreeSet::new(), Some(20)).unwrap();
        let flat: Vec<_> = events.iter().map(|e| (e.scan_code, e.is_down)).collect();
        assert_eq!(flat, [(224, true), (226, true), (76, true), (76, false), (226, false), (224, false)]);
        assert!(events.iter().all(|e| e.delay == Some(20)));
        let toggle = sequence_events("ControlLeft:toggle", &down, None).unwrap();
        assert_eq!(toggle, [KeyEvent { scan_code: 224, is_down: false, delay: None }]);
        assert!(sequence_events("Nope", &down, None).is_err());
        assert!(sequence_events("KeyA+", &down, None).is_err());
    }

    #[test]
    fn shortcuts_keep_held_modifiers() {
        for (shortcut, modifier, key) in [("AltLeft+Tab", 226, 43), ("MetaLeft+KeyL", 227, 15)] {
            let events = sequence_events(shortcut, &BTreeSet::from([modifier]), None).unwrap();
            assert_eq!(events, [KeyEvent { scan_code: key, is_down: true, delay: None }, KeyEvent { scan_code: key, is_down: false, delay: None }]);
        }
    }

    fn flat(events: &[KeyEvent]) -> Vec<(u8, bool)> {
        events.iter().map(|e| (e.scan_code, e.is_down)).collect()
    }

    #[test]
    fn keys_pressed_with_cmd_are_released_on_a_mac() {
        let none = BTreeSet::new();
        // Cmd+R: macOS sends no keyup for the R.
        assert_eq!(flat(&key_events(true, true, 21, true, &none)), [(21, true), (21, false)]);
        assert_eq!(flat(&key_events(false, true, 21, true, &none)), [(21, true)]);
        // Cmd itself and other modifiers are held.
        assert_eq!(flat(&key_events(true, true, 227, true, &none)), [(227, true)]);
        assert_eq!(flat(&key_events(true, true, 225, true, &none)), [(225, true)]);
        // A key pressed before Cmd and released under it goes with Cmd.
        let held = BTreeSet::from([4, 225, 227]);
        assert_eq!(flat(&key_events(true, false, 227, false, &held)), [(4, false), (227, false)]);
        assert_eq!(flat(&key_events(false, false, 227, false, &held)), [(227, false)]);
    }

    #[test]
    fn caps_lock_is_a_whole_press_on_a_mac() {
        for is_down in [true, false] {
            assert_eq!(flat(&key_events(true, false, 57, is_down, &BTreeSet::new())), [(57, true), (57, false)]);
            assert_eq!(flat(&key_events(false, false, 57, is_down, &BTreeSet::new())), [(57, is_down)]);
        }
    }

    #[test]
    fn alt_and_win_are_not_released_as_a_tap() {
        let release = |keys: &[u8], held: &[u8]| flat(&release_keys(&keys.iter().copied().collect(), &held.iter().copied().collect()));
        assert_eq!(release(&[227], &[227]), [(224, true), (224, false), (227, false)]);
        assert_eq!(release(&[4, 226], &[4, 226]), [(224, true), (224, false), (4, false), (226, false)]);
        // Ctrl is held with it, by the user or for the release: no tap.
        assert_eq!(release(&[224, 226], &[224, 226]), [(224, false), (226, false)]);
        assert_eq!(release(&[226], &[226, 228]), [(226, false)]);
        assert_eq!(release(&[4, 225], &[4, 225]), [(4, false), (225, false)]);
        assert!(release(&[], &[]).is_empty());
    }

    #[test]
    fn only_a_modifier_left_held_or_released_counts_as_a_change() {
        let changes = |sequence: &str, pressed: &[u8]| {
            let pressed = pressed.iter().copied().collect();
            changes_modifiers(&sequence_events(sequence, &pressed, None).unwrap(), &pressed)
        };
        assert!(changes("ControlLeft:toggle", &[]));
        assert!(changes("ControlLeft:toggle", &[4, 224]));
        assert!(!changes("ControlLeft:down", &[224]));
        assert!(!changes("ControlLeft+AltLeft+Delete", &[]));
        assert!(!changes("KeyA:down", &[225]));
    }

    #[test]
    fn codes_become_presses_and_releases() {
        let events = codes_to_events(&[vec![225, 30], vec![4]]);
        let flat: Vec<_> = events.iter().map(|e| (e.scan_code, e.is_down)).collect();
        assert_eq!(flat, [(225, true), (30, true), (30, false), (225, false), (4, true), (4, false)]);
    }
}
