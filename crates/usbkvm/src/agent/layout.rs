//! Keyboard layouts for typing text: the layout files the web UI embeds
//! (`kvm/kbd/<id>.json`, from kbdlayout.info), so text sent by agents types what it
//! says on the host's layout, dead keys included.
//!
//! A layout file maps each character to the steps that type it: each step is one chord
//! of HID usages pressed together, e.g. `"a": [[4]]`, and dead keys take several steps:
//! `"'": [[52], [44]]` on US-International (the dead quote, then space).

use std::collections::HashMap;

use super::keys::{self, LEFT_SHIFT, MAX_KEY_USAGE};
use crate::assets::Assets;

pub const DEFAULT_LAYOUT: &str = "kbdus";

/// Keys pressed together.
pub type Chord = Vec<u8>;

#[derive(Debug, Clone)]
pub struct KeyboardLayout {
    pub id: String,
    map: HashMap<char, Vec<Chord>>,
}

impl KeyboardLayout {
    /// The layout `id` (a file name such as `kbdus` or `kbdusx`) from the embedded assets.
    pub fn load(assets: &Assets, id: &str) -> Result<Self, String> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Err(format!("invalid keyboard layout name '{id}'"));
        }
        let asset = assets.get(&format!("kvm/kbd/{id}.json")).ok_or_else(|| format!("unknown keyboard layout '{id}' (see crates/webui/static/kvm/kbd)"))?;
        Self::parse(id, &asset.content)
    }

    pub fn parse(id: &str, json: &[u8]) -> Result<Self, String> {
        let file: HashMap<String, Vec<Chord>> = serde_json::from_slice(json).map_err(|e| format!("keyboard layout '{id}': {e}"))?;
        let mut map = HashMap::new();
        for (text, steps) in file {
            let mut chars = text.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else { continue };
            // Control characters are Ctrl+key combinations in these files, not text.
            if c.is_control() {
                continue;
            }
            // The boot keyboard only declares usages up to 0x65 (and the modifiers).
            let typeable = !steps.is_empty()
                && steps.iter().all(|chord| !chord.is_empty() && chord.iter().all(|u| keys::is_modifier(*u) || (0x04..=MAX_KEY_USAGE).contains(u)));
            if typeable {
                map.insert(c, steps);
            }
        }
        Ok(Self { id: id.to_owned(), map })
    }

    /// The key steps that type `c` with Caps Lock in the state given: `None` when this layout
    /// cannot type it. Enter and Tab type themselves.
    pub fn steps(&self, c: char, caps_lock: bool) -> Option<Vec<Chord>> {
        match c {
            '\n' => return Some(vec![vec![0x28]]),
            '\t' => return Some(vec![vec![0x2B]]),
            _ => {}
        }
        let mut steps = self.map.get(&c)?.clone();
        // Caps Lock swaps the case of letters typed with or without Shift alone: undo it with Shift.
        if caps_lock && c.is_alphabetic() {
            let last = steps.last_mut().unwrap();
            let keys: Vec<u8> = last.iter().copied().filter(|u| !keys::is_modifier(*u)).collect();
            let modifiers: Vec<u8> = last.iter().copied().filter(|u| keys::is_modifier(*u)).collect();
            if keys.len() == 1 && (modifiers.is_empty() || modifiers == [LEFT_SHIFT]) {
                *last = if modifiers.is_empty() { vec![LEFT_SHIFT, keys[0]] } else { keys };
            }
        }
        Some(steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(id: &str) -> KeyboardLayout {
        KeyboardLayout::load(&Assets::embedded(), id).unwrap()
    }

    #[test]
    fn us_layout() {
        let us = layout("kbdus");
        assert_eq!(us.steps('a', false), Some(vec![vec![0x04]]));
        assert_eq!(us.steps('A', false), Some(vec![vec![LEFT_SHIFT, 0x04]]));
        assert_eq!(us.steps('A', true), Some(vec![vec![0x04]]));
        assert_eq!(us.steps('a', true), Some(vec![vec![LEFT_SHIFT, 0x04]]));
        assert_eq!(us.steps('@', false), Some(vec![vec![LEFT_SHIFT, 0x1F]]));
        assert_eq!(us.steps('\\', false), Some(vec![vec![0x31]]));
        assert_eq!(us.steps('\n', false), Some(vec![vec![0x28]]));
        assert_eq!(us.steps('é', false), None);
        assert_eq!(us.steps('\u{1c}', false), None);
    }

    #[test]
    fn us_international_dead_keys() {
        let intl = layout("kbdusx");
        // The quote is a dead key: quote, then space.
        assert_eq!(intl.steps('\'', false), Some(vec![vec![0x34], vec![0x2C]]));
        assert_eq!(intl.steps('"', false), Some(vec![vec![LEFT_SHIFT, 0x34], vec![0x2C]]));
        assert_eq!(intl.steps('á', false), Some(vec![vec![0xE6, 0x04]]));
        assert_eq!(intl.steps('a', false), Some(vec![vec![0x04]]));
    }

    #[test]
    fn latin_american() {
        let la = layout("kbdla");
        assert_eq!(la.steps('@', false), Some(vec![vec![0xE6, 0x14]]));
        assert_eq!(la.steps('ñ', false), Some(vec![vec![0x33]]));
        assert_eq!(la.steps('ñ', true), Some(vec![vec![LEFT_SHIFT, 0x33]]));
        assert_eq!(la.steps('á', false), Some(vec![vec![0x2F], vec![0x04]]));
    }

    #[test]
    fn bad_names() {
        let assets = Assets::embedded();
        assert!(KeyboardLayout::load(&assets, "../x").is_err());
        assert!(KeyboardLayout::load(&assets, "nope").unwrap_err().contains("unknown keyboard layout 'nope'"));
    }
}
