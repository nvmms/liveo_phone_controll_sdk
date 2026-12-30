use crate::{Error, Result};

/// One desktop keystroke translated to Android key codes and USB HID page 7.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keystroke {
    pub(crate) android: u8,
    pub(crate) usage: u8,
    pub(crate) shift: bool,
    pub(crate) ctrl: bool,
}

impl Keystroke {
    /// Accepts KeyboardEvent.key names or a printable US-layout ASCII character.
    /// The character already reflects Caps Lock and Shift. Ctrl+A/C/X/Z map to
    /// Command on iOS.
    /// Paste and desktop IME commits go through Device::input_text.
    pub fn new(key: &str, shift: bool, ctrl: bool) -> Result<Self> {
        if ctrl && (shift || !matches!(key, "a" | "A" | "c" | "C" | "x" | "X" | "z" | "Z")) {
            return Err(Error::Unsupported("keyboard shortcut"));
        }
        let (android, usage, shift) = match key {
            "Enter" => (66, 40, shift),
            "Escape" => (111, 41, shift),
            "Backspace" => (67, 42, shift),
            "Tab" => (61, 43, shift),
            " " => (62, 44, shift),
            "Home" => (122, 74, shift),
            "PageUp" => (92, 75, shift),
            "Delete" => (112, 76, shift),
            "End" => (123, 77, shift),
            "PageDown" => (93, 78, shift),
            "ArrowRight" => (22, 79, shift),
            "ArrowLeft" => (21, 80, shift),
            "ArrowDown" => (20, 81, shift),
            "ArrowUp" => (19, 82, shift),
            _ if key.len() == 1 => {
                let ch = key.as_bytes()[0];
                if ch.is_ascii_alphabetic() {
                    let index = ch.to_ascii_lowercase() - b'a';
                    (29 + index, 4 + index, !ctrl && ch.is_ascii_uppercase())
                } else {
                    const SYMBOLS: [(u8, u8, u8, u8); 21] = [
                        (b'1', b'!', 8, 30),
                        (b'2', b'@', 9, 31),
                        (b'3', b'#', 10, 32),
                        (b'4', b'$', 11, 33),
                        (b'5', b'%', 12, 34),
                        (b'6', b'^', 13, 35),
                        (b'7', b'&', 14, 36),
                        (b'8', b'*', 15, 37),
                        (b'9', b'(', 16, 38),
                        (b'0', b')', 7, 39),
                        (b'-', b'_', 69, 45),
                        (b'=', b'+', 70, 46),
                        (b'[', b'{', 71, 47),
                        (b']', b'}', 72, 48),
                        (b'\\', b'|', 73, 49),
                        (b';', b':', 74, 51),
                        (b'\'', b'"', 75, 52),
                        (b'`', b'~', 68, 53),
                        (b',', b'<', 55, 54),
                        (b'.', b'>', 56, 55),
                        (b'/', b'?', 76, 56),
                    ];
                    let (_, upper, android, usage) = SYMBOLS
                        .into_iter()
                        .find(|&(a, b, _, _)| ch == a || ch == b)
                        .ok_or(Error::Unsupported("keyboard character"))?;
                    (android, usage, ch == upper)
                }
            }
            _ => return Err(Error::Unsupported("keyboard key")),
        };
        Ok(Self {
            android,
            usage,
            shift,
            ctrl,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_ascii_has_distinct_keys_on_both_platforms() {
        let mut android = std::collections::HashSet::new();
        let mut ios = std::collections::HashSet::new();
        for ch in ' '..='~' {
            let k = Keystroke::new(&ch.to_string(), false, false).unwrap();
            assert!(android.insert((k.android, k.shift)));
            assert!(ios.insert((k.usage, k.shift)));
        }
        let k = Keystroke::new("Home", true, false).unwrap();
        assert_eq!((k.android, k.usage, k.shift), (122, 74, true));
        assert!(Keystroke::new("中", false, false).is_err());
        assert!(Keystroke::new("v", false, true).is_err());
        assert!(Keystroke::new(" ", false, true).is_err());
        assert!(Keystroke::new("Enter", false, true).is_err());
    }
}
