// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Channel names as the card's pdNm property carries them, and the one
//! parser and validator for them, shared by the plug-in, the control module
//! and the bench tool. Pure: no allocation beyond the result.
//!
//! A value is the word `clear`, or lines separated by `\n`, each
//! `i<N>=<name>` (an input) or `o<N>=<name>` (an output): N is digits only,
//! 1 to 256; the name is trimmed, at most 63 bytes of UTF-8, and holds no
//! control character; an empty name clears the channel. At most 512 lines;
//! no blank line, so no trailing line break; the empty value is not valid.
//! Anything else refuses the whole value.

/// Longest name, in bytes of UTF-8, after trimming.
pub const MAX_NAME_BYTES: usize = 63;
/// Highest channel number a name may be given for.
pub const MAX_NAMED_CHANNEL: u32 = 256;
/// Most lines a value may have (256 inputs and 256 outputs).
pub const MAX_LINES: usize = 512;
/// Most UTF-16 units a pdNm or pdCh CFString may have before it is read at
/// all. The longest legal names text is about 35,000 bytes.
pub const MAX_TEXT_UNITS: usize = 65_536;

/// What a pdNm value asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamesEdit {
    /// Every name goes.
    Clear,
    /// (is an input, channel from 1, trimmed name) in order.
    Set(Vec<(bool, u32, String)>),
}

/// One line `i<N>=<name>` or `o<N>=<name>`: (is an input, N, trimmed name).
pub fn parse_line(line: &str) -> Option<(bool, u32, String)> {
    let (key, name) = line.split_once('=')?;
    let (side, number) = key.split_at_checked(1)?;
    let input = match side {
        "i" => true,
        "o" => false,
        _ => return None,
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let channel = number
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=MAX_NAMED_CHANNEL).contains(n))?;
    let name = name.trim();
    if name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        return None;
    }
    Some((input, channel, name.to_string()))
}

/// The lines of `text` (not `clear`), or None when any is not valid or
/// there are more than 512. Checked before anything is built in proportion
/// to the input.
pub fn parse_lines(text: &str) -> Option<Vec<(bool, u32, String)>> {
    if text.split('\n').take(MAX_LINES + 1).count() > MAX_LINES {
        return None;
    }
    text.split('\n').map(parse_line).collect()
}

/// A whole pdNm value.
pub fn parse_edit(text: &str) -> Option<NamesEdit> {
    if text == "clear" {
        return Some(NamesEdit::Clear);
    }
    parse_lines(text).map(NamesEdit::Set)
}

/// What the card sent back, as (channel, name) for inputs then for outputs
/// (the empty text is no names).
#[allow(clippy::type_complexity)]
pub fn parse_list(text: &str) -> Option<(Vec<(u32, String)>, Vec<(u32, String)>)> {
    let (mut inputs, mut outputs) = (Vec::new(), Vec::new());
    if text.is_empty() {
        return Some((inputs, outputs));
    }
    for (input, n, name) in parse_lines(text)? {
        if input { &mut inputs } else { &mut outputs }.push((n, name));
    }
    Some((inputs, outputs))
}

/// Values every user of the parser must accept: (text, number of lines).
pub const GOOD: &[(&str, usize)] = &[
    ("i1=L", 1),
    ("o2=Sub", 1),
    ("i1=L\no2=Sub", 2),
    ("i1=", 1),
    ("i256=x", 1),
    ("o256=x", 1),
    ("i1=  padded  ", 1),
    ("i1=a=b", 1),
    ("i1=\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}a", 1),
];

/// Values every user of the parser must refuse.
pub const BAD: &[&str] = &[
    "",
    "x1=L",
    "i0=L",
    "o0=L",
    "i257=L",
    "i+1=L",
    "i-1=L",
    "i 1=L",
    "i=L",
    "i1",
    "I1=L",
    "i1=A\n",
    "\ni1=A",
    "i1=A\n\ni2=B",
    "i1=A\nbad",
    "i1=a\rb",
    "i1=a\tb",
    "i1=a\u{0}b",
    "i1=a\u{7f}b",
    "i1=a\u{85}b",
    "clear\ni1=A",
    "Clear",
    "i99999999999=L",
    "i1=\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn good_values_parse() {
        for (text, lines) in GOOD {
            let Some(NamesEdit::Set(set)) = parse_edit(text) else {
                panic!("{text:?} refused")
            };
            if *lines > 0 {
                assert_eq!(set.len(), *lines, "{text:?}");
            }
        }
        assert_eq!(parse_edit("clear"), Some(NamesEdit::Clear));
    }

    #[test]
    fn bad_values_are_refused_whole() {
        for text in BAD {
            assert_eq!(parse_edit(text), None, "{text:?}");
            assert_eq!(
                parse_list(text).filter(|_| !text.is_empty()),
                None,
                "{text:?}"
            );
        }
    }

    #[test]
    fn names_are_trimmed_and_numbers_are_digits() {
        assert_eq!(parse_line("i1=  L R  "), Some((true, 1, "L R".to_string())));
        assert_eq!(parse_line("o12=x"), Some((false, 12, "x".to_string())));
    }

    #[test]
    fn at_most_512_lines() {
        let lines = |n: usize| {
            (0..n)
                .map(|i| format!("i{}=x", i % 256 + 1))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(parse_edit(&lines(512)).is_some());
        assert_eq!(parse_edit(&lines(513)), None);
        assert_eq!(parse_edit(&lines(100_000)), None);
    }

    #[test]
    fn list_reads_back_in_order() {
        let (i, o) = parse_list("i1=L\ni2=R\no1=Main").unwrap();
        assert_eq!((i.len(), o.len()), (2, 1));
        assert_eq!(parse_list(""), Some((vec![], vec![])));
    }
}
