//! What a phone keyboard types, without the DOM. Phone keyboards edit text instead of
//! pressing keys (they compose words, replace them and send no key codes), so they get a
//! hidden text field, and the difference between its text before and after each edit is
//! repeated on the remote computer.

use crate::keys::{self, KeyboardLayout};

/// What the empty field holds: spaces for Backspace to delete.
pub const EMPTY: &str = "\u{a0}\u{a0}";
const NO_BREAK_SPACE: u16 = 0xA0;

/// The text of the field that the remote computer has too, in UTF-16.
pub struct Field {
    typed: Vec<u16>,
}

/// The keys that repeat an edit, and the characters the layout has no keys for.
#[derive(Debug, PartialEq, Eq)]
pub struct Edit {
    pub codes: Vec<Vec<u8>>,
    pub unsupported: String,
}

impl Default for Field {
    fn default() -> Self {
        Self { typed: EMPTY.encode_utf16().collect() }
    }
}

impl Field {
    /// The field now holds `value`: Backspace for each character gone, then the new ones.
    pub fn edit(&mut self, value: &str, layout: &KeyboardLayout) -> Edit {
        let value: Vec<u16> = value.encode_utf16().collect();
        let mut missing = Vec::new();
        keys::hid_codes_from_text(&value, layout, &mut missing);
        missing.retain(|&i| value[i] != NO_BREAK_SPACE);
        // What cannot be typed is not on the remote computer, so it is not deleted there later.
        let typed: Vec<u16> = value.iter().enumerate().filter(|(i, _)| !missing.contains(i)).map(|(_, unit)| *unit).collect();

        let same = self.typed.iter().zip(&typed).take_while(|(a, b)| a == b).count();
        let mut codes = vec![vec![keys::BACKSPACE]; self.typed.len() - same];
        codes.extend(keys::hid_codes_from_text(&typed[same..], layout, &mut Vec::new()));
        self.typed = typed;
        Edit { codes, unsupported: keys::characters_at(&value, &missing) }
    }

    /// No word is in progress, so the field can be emptied. Until then the keyboard may still
    /// replace the word (a suggestion, a correction), and the field has to hold it.
    pub fn between_words(&self) -> bool {
        let start: Vec<u16> = EMPTY.encode_utf16().collect();
        !self.typed.starts_with(&start) || self.typed.last().is_none_or(|&unit| char::from_u32(unit.into()).is_some_and(char::is_whitespace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACK: &str = "<";

    /// What an edit does on the remote computer: letters, `<` for Backspace, `\n` for Enter.
    fn keys_of(field: &mut Field, value: &str) -> String {
        let edit = field.edit(&format!("{EMPTY}{value}"), &us());
        assert_eq!(edit.unsupported, "");
        text_of(&edit)
    }

    fn text_of(edit: &Edit) -> String {
        edit.codes
            .iter()
            .map(|chord| match chord.as_slice() {
                [keys::BACKSPACE] => BACK.to_owned(),
                [keys::ENTER] => "\n".to_owned(),
                [44] => " ".to_owned(),
                [letter @ 4..=29] => char::from(b'a' + letter - 4).to_string(),
                other => panic!("unexpected keys {other:?}"),
            })
            .collect()
    }

    fn us() -> KeyboardLayout {
        let path = format!("{}/static/kvm/kbd/kbdus.json", env!("CARGO_MANIFEST_DIR"));
        KeyboardLayout::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn words_grow_and_change_while_composed() {
        let mut field = Field::default();
        let sent: String = ["h", "he", "hey", "he", "the", "the "].iter().map(|value| keys_of(&mut field, value)).collect();
        assert_eq!(sent, "hey<<<the ");
        assert!(field.between_words());
    }

    #[test]
    fn a_replaced_word_is_typed_again_from_where_it_differs() {
        let mut field = Field::default();
        keys_of(&mut field, "teh");
        assert!(!field.between_words());
        assert_eq!(keys_of(&mut field, "the "), "<<he ");
        assert_eq!(keys_of(&mut field, "the \n"), "\n");
    }

    #[test]
    fn backspace_works_in_the_empty_field() {
        let mut field = Field::default();
        assert!(field.between_words());
        assert_eq!(text_of(&field.edit("\u{a0}", &us())), BACK);
        assert!(field.between_words());
        assert_eq!(text_of(&field.edit("", &us())), BACK);
        assert!(field.between_words());
    }

    #[test]
    fn what_the_layout_lacks_is_reported_and_never_deleted() {
        let mut field = Field::default();
        let edit = field.edit(&format!("{EMPTY}a\u{1F600}b"), &us());
        assert_eq!((text_of(&edit).as_str(), edit.unsupported.as_str()), ("ab", "\u{1F600}"));
        // Only the b and the a existed on the remote computer.
        assert_eq!(keys_of(&mut field, ""), "<<");
    }
}
