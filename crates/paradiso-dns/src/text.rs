// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Text from the network, made safe to show on a terminal or in a log.
//!
//! A name a device announces can hold anything: an escape sequence that
//! recolours, moves the cursor or (OSC 52) writes the clipboard, a newline
//! that forges a line of output, or a bidirectional override that makes
//! the text read differently from its bytes. [`shown`] writes such
//! characters as `\u{..}` and a backslash as `\\`, so what is shown is
//! printable and stands for one text only. The text itself is kept as it
//! came, for matching.

use core::fmt;

/// Whether `ch` is written escaped when shown:
///
/// - a control character: C0, DEL, and C1 (U+0080 to U+009F, which holds
///   the 8-bit CSI, U+009B);
/// - a bidirectional embedding, override or isolate (U+202A to U+202E,
///   U+2066 to U+2069), or mark (U+200E, U+200F, U+061C);
/// - a line or paragraph separator (U+2028, U+2029);
/// - a character that prints as nothing, so that two different names
///   would print alike: the soft hyphen (U+00AD), the Mongolian vowel
///   separator (U+180E), zero-width space, non-joiner and joiner (U+200B
///   to U+200D), the word joiner and invisible operators (U+2060 to
///   U+2064), the byte order mark (U+FEFF), the tags (U+E0000 to
///   U+E007F) and the variation selectors (U+FE00 to U+FE0F, U+E0100 to
///   U+E01EF; an emoji's presentation selector is shown escaped too).
pub fn is_hidden(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{AD}'
                | '\u{61C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

/// Text to show, with [`is_hidden`] characters written as `\u{..}` (hex)
/// and a backslash as `\\`.
#[derive(Debug, Clone, Copy)]
pub struct Shown<'a>(pub &'a str);

/// `text`, to show: see [`Shown`].
pub fn shown(text: &str) -> Shown<'_> {
    Shown(text)
}

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut plain = 0;
        for (at, ch) in self.0.char_indices() {
            if ch == '\\' || is_hidden(ch) {
                f.write_str(&self.0[plain..at])?;
                if ch == '\\' {
                    f.write_str("\\\\")?;
                } else {
                    write!(f, "\\u{{{:x}}}", ch as u32)?;
                }
                plain = at + ch.len_utf8();
            }
        }
        f.write_str(&self.0[plain..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn safe(text: &str) -> bool {
        !text.chars().any(is_hidden)
    }

    #[test]
    fn escapes_and_bidi_overrides_are_shown_escaped() {
        for (raw, want) in [
            ("Stage \u{1b}[2J", "Stage \\u{1b}[2J"),
            ("A\u{9b}31mB", "A\\u{9b}31mB"),
            (
                "x\u{1b}]52;c;ZXZpbA==\u{7}y",
                "x\\u{1b}]52;c;ZXZpbA==\\u{7}y",
            ),
            ("one\r\nfake line", "one\\u{d}\\u{a}fake line"),
            ("abc\u{202e}fed", "abc\\u{202e}fed"),
            ("\u{2066}L\u{2069}", "\\u{2066}L\\u{2069}"),
            ("del\u{7f}", "del\\u{7f}"),
            ("a\\u{1b}", "a\\\\u{1b}"),
            ("Bühne 1", "Bühne 1"),
        ] {
            let out = format!("{}", shown(raw));
            assert_eq!(out, want, "{raw:?}");
            assert!(safe(&out), "{out:?}");
        }
    }

    #[test]
    fn invisible_characters_are_shown_escaped() {
        // Two names that print alike must not: zero-width and invisible
        // format characters, marks, the soft hyphen, tags and variation
        // selectors are all written out.
        for ch in [
            '\u{ad}',
            '\u{61c}',
            '\u{180e}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{200e}',
            '\u{200f}',
            '\u{2060}',
            '\u{2061}',
            '\u{2064}',
            '\u{feff}',
            '\u{fe00}',
            '\u{fe0f}',
            '\u{e0000}',
            '\u{e0041}',
            '\u{e007f}',
            '\u{e0100}',
            '\u{e01ef}',
        ] {
            let raw = format!("Mix{ch}1");
            let out = format!("{}", shown(&raw));
            assert_eq!(out, format!("Mix\\u{{{:x}}}1", ch as u32), "{raw:?}");
            assert_ne!(out, format!("{}", shown("Mix1")));
        }
        // Visible neighbours stay as they are.
        for ch in ['\u{2010}', '\u{2065}', '\u{fe10}', '\u{e0080}', 'é', '中'] {
            assert!(!is_hidden(ch), "{ch:?}");
        }
    }

    #[test]
    fn what_is_shown_stands_for_one_text() {
        // A raw backslash sequence and the character it would spell are
        // shown differently.
        assert_ne!(
            format!("{}", shown("\u{1b}")),
            format!("{}", shown("\\u{1b}"))
        );
    }
}
