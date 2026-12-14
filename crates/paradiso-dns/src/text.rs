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

/// Whether `ch` is written escaped when shown: a control character (C0,
/// DEL, and C1, U+0080 to U+009F, which holds the 8-bit CSI, U+009B), a
/// bidirectional embedding, override or isolate (U+202A to U+202E, U+2066
/// to U+2069), or a line or paragraph separator (U+2028, U+2029).
pub fn is_hidden(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}'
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
    fn what_is_shown_stands_for_one_text() {
        // A raw backslash sequence and the character it would spell are
        // shown differently.
        assert_ne!(
            format!("{}", shown("\u{1b}")),
            format!("{}", shown("\\u{1b}"))
        );
    }
}
