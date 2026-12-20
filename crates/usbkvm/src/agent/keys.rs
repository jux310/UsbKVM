//! Key names and HID keyboard usages. Single-character key names are the keys at those
//! positions on a US (ANSI) keyboard; text is typed with the host's layout (`super::layout`).

pub const LEFT_SHIFT: u8 = 0xE1;

/// The boot keyboard report descriptor only declares usages up to 0x65, plus the modifiers.
pub const MAX_KEY_USAGE: u8 = 0x65;

const UNSHIFTED_SYMBOLS: &str = "-=[]\\";
const SHIFTED_SYMBOLS: &str = "_+{}|";
const UNSHIFTED_SYMBOLS2: &str = ";'`,./";
const SHIFTED_SYMBOLS2: &str = ":\"~<>?";
const SHIFTED_DIGITS: &str = ")!@#$%^&*(";

const NAMES: &[(&str, u8)] = &[
    ("ctrl", 0xE0),
    ("control", 0xE0),
    ("lctrl", 0xE0),
    ("shift", 0xE1),
    ("lshift", 0xE1),
    ("alt", 0xE2),
    ("lalt", 0xE2),
    ("option", 0xE2),
    ("win", 0xE3),
    ("windows", 0xE3),
    ("meta", 0xE3),
    ("super", 0xE3),
    ("cmd", 0xE3),
    ("gui", 0xE3),
    ("lwin", 0xE3),
    ("rctrl", 0xE4),
    ("rshift", 0xE5),
    ("ralt", 0xE6),
    ("altgr", 0xE6),
    ("rwin", 0xE7),
    ("enter", 0x28),
    ("return", 0x28),
    ("esc", 0x29),
    ("escape", 0x29),
    ("backspace", 0x2A),
    ("tab", 0x2B),
    ("space", 0x2C),
    ("minus", 0x2D),
    ("equal", 0x2E),
    ("equals", 0x2E),
    ("plus", 0x2E),
    ("lbracket", 0x2F),
    ("rbracket", 0x30),
    ("backslash", 0x31),
    ("semicolon", 0x33),
    ("quote", 0x34),
    ("backquote", 0x35),
    ("grave", 0x35),
    ("comma", 0x36),
    ("period", 0x37),
    ("dot", 0x37),
    ("slash", 0x38),
    ("capslock", 0x39),
    ("caps_lock", 0x39),
    ("printscreen", 0x46),
    ("print_screen", 0x46),
    ("prtsc", 0x46),
    ("scrolllock", 0x47),
    ("scroll_lock", 0x47),
    ("pause", 0x48),
    ("insert", 0x49),
    ("ins", 0x49),
    ("home", 0x4A),
    ("pageup", 0x4B),
    ("page_up", 0x4B),
    ("pgup", 0x4B),
    ("delete", 0x4C),
    ("del", 0x4C),
    ("end", 0x4D),
    ("pagedown", 0x4E),
    ("page_down", 0x4E),
    ("pgdn", 0x4E),
    ("right", 0x4F),
    ("left", 0x50),
    ("down", 0x51),
    ("up", 0x52),
    ("numlock", 0x53),
    ("num_lock", 0x53),
    ("kp_divide", 0x54),
    ("kp_multiply", 0x55),
    ("kp_minus", 0x56),
    ("kp_plus", 0x57),
    ("kp_enter", 0x58),
    ("kp_1", 0x59),
    ("kp_2", 0x5A),
    ("kp_3", 0x5B),
    ("kp_4", 0x5C),
    ("kp_5", 0x5D),
    ("kp_6", 0x5E),
    ("kp_7", 0x5F),
    ("kp_8", 0x60),
    ("kp_9", 0x61),
    ("kp_0", 0x62),
    ("kp_period", 0x63),
    ("menu", 0x65),
    ("apps", 0x65),
];

/// The first name of a usage (`ctrl`, `enter`, `a`, `1`), or `0x..` when it has none.
pub fn usage_name(usage: u8) -> String {
    if let Some((name, _)) = NAMES.iter().find(|(_, u)| *u == usage) {
        return (*name).to_owned();
    }
    match usage {
        0x04..=0x1D => ((b'a' + usage - 0x04) as char).to_string(),
        0x1E..=0x26 => ((b'1' + usage - 0x1E) as char).to_string(),
        0x27 => "0".to_owned(),
        0x3A..=0x45 => format!("f{}", usage - 0x3A + 1),
        _ => format!("0x{usage:02x}"),
    }
}

pub fn is_modifier(usage: u8) -> bool {
    (0xE0..=0xE7).contains(&usage)
}

pub fn is_valid_usage(usage: i64) -> bool {
    (0x04..=MAX_KEY_USAGE as i64).contains(&usage) || (0xE0..=0xE7).contains(&usage)
}

/// Maps a character to the key that types it on a US layout, without Caps Lock:
/// `(usage, shift)`.
pub fn map_char(c: char) -> Option<(u8, bool)> {
    let index_in = |s: &str| s.chars().position(|x| x == c);
    if c.is_ascii_lowercase() {
        Some((0x04 + (c as u8 - b'a'), false))
    } else if c.is_ascii_uppercase() {
        Some((0x04 + (c as u8 - b'A'), true))
    } else if ('1'..='9').contains(&c) {
        Some((0x1E + (c as u8 - b'1'), false))
    } else if c == '0' {
        Some((0x27, false))
    } else if c == '\n' {
        Some((0x28, false))
    } else if c == '\t' {
        Some((0x2B, false))
    } else if c == ' ' {
        Some((0x2C, false))
    } else if let Some(i) = index_in(SHIFTED_DIGITS) {
        Some((if i == 0 { 0x27 } else { 0x1E + i as u8 - 1 }, true))
    } else if let Some(i) = index_in(UNSHIFTED_SYMBOLS) {
        Some((0x2D + i as u8, false))
    } else if let Some(i) = index_in(SHIFTED_SYMBOLS) {
        Some((0x2D + i as u8, true))
    } else if let Some(i) = index_in(UNSHIFTED_SYMBOLS2) {
        Some((0x33 + i as u8, false))
    } else {
        index_in(SHIFTED_SYMBOLS2).map(|i| (0x33 + i as u8, true))
    }
}

/// Parses a chord like "ctrl+shift+esc", "enter", "alt+f4" or "ctrl+0x2c" into HID usages,
/// in press order. The error messages are part of the agent API's `400` responses.
pub fn parse_chord(chord: &str) -> Result<Vec<u8>, String> {
    if chord.trim().is_empty() {
        return Err("empty key chord".to_owned());
    }

    let mut usages = Vec::new();
    for raw in chord.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(format!("empty key name in \"{chord}\" (use \"plus\" for the + key)"));
        }
        if !parse_key(token, &mut usages) {
            return Err(format!("unknown key \"{token}\" in \"{chord}\""));
        }
    }

    let mut key_count = 0;
    for (i, usage) in usages.iter().enumerate() {
        if usages.iter().position(|u| u == usage) != Some(i) {
            return Err(format!("repeated key in \"{chord}\""));
        }
        if !is_modifier(*usage) {
            key_count += 1;
        }
    }

    if key_count > 6 {
        return Err(format!("more than 6 non-modifier keys in \"{chord}\""));
    }

    Ok(usages)
}

fn parse_key(token: &str, usages: &mut Vec<u8>) -> bool {
    if let Some((_, usage)) = NAMES.iter().find(|(name, _)| name.eq_ignore_ascii_case(token)) {
        usages.push(*usage);
        return true;
    }

    // A usage in hex: "0x2c".
    if let Some(hex) = token.strip_prefix("0x").or_else(|| token.strip_prefix("0X")) {
        let usage = hex.bytes().all(|b| b.is_ascii_hexdigit()).then(|| u8::from_str_radix(hex, 16).ok()).flatten();
        return match usage {
            Some(usage) if is_valid_usage(usage.into()) => {
                usages.push(usage);
                true
            }
            _ => false,
        };
    }

    // A function key: "f1" to "f12".
    if let Some(digits) = token.strip_prefix(['f', 'F']).filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) {
        return match digits.parse::<u8>() {
            Ok(n @ 1..=12) => {
                usages.push(0x3A + n - 1);
                true
            }
            _ => false,
        };
    }

    // A single character.
    let mut chars = token.chars();
    let first = chars.next().unwrap();
    if chars.next().is_none()
        && first != '\n'
        && first != '\t'
        && let Some((usage, shift)) = map_char(first)
    {
        if shift && !usages.contains(&LEFT_SHIFT) {
            usages.push(LEFT_SHIFT);
        }
        usages.push(usage);
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(s: &str) -> Vec<u8> {
        parse_chord(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn chords() {
        assert_eq!(chord("ctrl+shift+esc"), vec![0xE0, 0xE1, 0x29]);
        assert_eq!(chord("enter"), vec![0x28]);
        assert_eq!(chord("alt+f4"), vec![0xE2, 0x3D]);
        assert_eq!(chord("ctrl+0x2c"), vec![0xE0, 0x2C]);
        assert_eq!(chord("CTRL+ALT+DEL"), vec![0xE0, 0xE2, 0x4C]);
        assert_eq!(chord(" win + r "), vec![0xE3, 0x15]);
        assert_eq!(chord("f1"), vec![0x3A]);
        assert_eq!(chord("F12"), vec![0x45]);
        assert_eq!(chord("f"), vec![0x09]);
        assert_eq!(chord("ctrl+A"), vec![0xE0, 0xE1, 0x04]);
        assert_eq!(chord("shift+A"), vec![0xE1, 0x04]);
        assert_eq!(chord("ctrl+plus"), vec![0xE0, 0x2E]);
        assert_eq!(chord("ctrl+!"), vec![0xE0, 0xE1, 0x1E]);
        assert_eq!(chord("0x04"), vec![0x04]);
        assert_eq!(chord("0X65"), vec![0x65]);
        assert_eq!(chord("0xE7"), vec![0xE7]);
        assert_eq!(chord("0x0000004"), vec![0x04]);
        assert_eq!(chord("0x00000000000e7"), vec![0xE7]);
        assert_eq!(chord("kp_enter"), vec![0x58]);
        assert_eq!(chord("menu"), vec![0x65]);
        assert_eq!(chord("a+b+c+d+e+f"), vec![4, 5, 6, 7, 8, 9]);
        assert_eq!(chord("page_down"), vec![0x4E]);
        assert_eq!(chord("print_screen"), vec![0x46]);
    }

    #[test]
    fn names_of_usages() {
        assert_eq!(usage_name(0xE0), "ctrl");
        assert_eq!(usage_name(0xE6), "ralt");
        assert_eq!(usage_name(0x04), "a");
        assert_eq!(usage_name(0x27), "0");
        assert_eq!(usage_name(0x3B), "f2");
        assert_eq!(usage_name(0x28), "enter");
        assert_eq!(usage_name(0x64), "0x64");
    }

    #[test]
    fn chord_errors() {
        assert_eq!(parse_chord("").unwrap_err(), "empty key chord");
        assert_eq!(parse_chord("  ").unwrap_err(), "empty key chord");
        assert_eq!(parse_chord("ctrl++").unwrap_err(), "empty key name in \"ctrl++\" (use \"plus\" for the + key)");
        assert_eq!(parse_chord("ctrl+foo").unwrap_err(), "unknown key \"foo\" in \"ctrl+foo\"");
        assert_eq!(parse_chord("f13").unwrap_err(), "unknown key \"f13\" in \"f13\"");
        assert_eq!(parse_chord("f0").unwrap_err(), "unknown key \"f0\" in \"f0\"");
        assert_eq!(parse_chord("f99999999999").unwrap_err(), "unknown key \"f99999999999\" in \"f99999999999\"");
        assert_eq!(parse_chord("0x66").unwrap_err(), "unknown key \"0x66\" in \"0x66\"");
        assert_eq!(parse_chord("0x03").unwrap_err(), "unknown key \"0x03\" in \"0x03\"");
        assert_eq!(parse_chord("0x").unwrap_err(), "unknown key \"0x\" in \"0x\"");
        assert_eq!(parse_chord("0x+4").unwrap_err(), "unknown key \"0x\" in \"0x+4\"");
        assert_eq!(parse_chord("0xFFFFFFFF").unwrap_err(), "unknown key \"0xFFFFFFFF\" in \"0xFFFFFFFF\"");
        assert_eq!(parse_chord("0x-4").unwrap_err(), "unknown key \"0x-4\" in \"0x-4\"");
        assert_eq!(parse_chord("f-1").unwrap_err(), "unknown key \"f-1\" in \"f-1\"");
        assert_eq!(parse_chord("ctrl+control").unwrap_err(), "repeated key in \"ctrl+control\"");
        assert_eq!(parse_chord("A+shift").unwrap_err(), "repeated key in \"A+shift\"");
        assert_eq!(parse_chord("a+b+c+d+e+f+g").unwrap_err(), "more than 6 non-modifier keys in \"a+b+c+d+e+f+g\"");
        assert_eq!(parse_chord("é").unwrap_err(), "unknown key \"é\" in \"é\"");
        assert_eq!(parse_chord("ab").unwrap_err(), "unknown key \"ab\" in \"ab\"");
    }

    #[test]
    fn characters() {
        assert_eq!(map_char('a'), Some((0x04, false)));
        assert_eq!(map_char('Z'), Some((0x1D, true)));
        assert_eq!(map_char('1'), Some((0x1E, false)));
        assert_eq!(map_char('0'), Some((0x27, false)));
        assert_eq!(map_char(')'), Some((0x27, true)));
        assert_eq!(map_char('!'), Some((0x1E, true)));
        assert_eq!(map_char('('), Some((0x26, true)));
        assert_eq!(map_char('-'), Some((0x2D, false)));
        assert_eq!(map_char('_'), Some((0x2D, true)));
        assert_eq!(map_char('\\'), Some((0x31, false)));
        assert_eq!(map_char('|'), Some((0x31, true)));
        assert_eq!(map_char(';'), Some((0x33, false)));
        assert_eq!(map_char('"'), Some((0x34, true)));
        assert_eq!(map_char('~'), Some((0x35, true)));
        assert_eq!(map_char('?'), Some((0x38, true)));
        assert_eq!(map_char('\n'), Some((0x28, false)));
        assert_eq!(map_char('\t'), Some((0x2B, false)));
        assert_eq!(map_char(' '), Some((0x2C, false)));
        assert_eq!(map_char('é'), None);
        assert_eq!(map_char('\r'), None);
    }
}
