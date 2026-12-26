// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The mark on a stream that a computer in two networks passes on from one
//! to the other: a line in its description that names the network it came
//! from. A stream that has it is not to be passed on again, or two such
//! computers could send one stream round for ever.
//!
//! The line is `a=anyway-passed-on:<network>`, of this library's own. A
//! receiver that does not know it leaves it out (RFC 8866 clause 5.13:
//! unknown attributes are ignored). The mark helps those who keep to it and
//! proves nothing: anybody can write it, or leave it out.

/// The attribute's name.
const NAME: &str = "anyway-passed-on";

/// The longest name of a network in the mark, in characters.
pub const MAX_NETWORK: usize = 64;

/// The mark: which network the stream came from, by the name the computer
/// that passes it on has for it (an ID made up when the two were joined).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassedOn(String);

impl PassedOn {
    /// The mark of a stream that came from `network`: 1 to [`MAX_NETWORK`]
    /// of the letters A to Z and a to z, digits, `-` and `_`. `None` for
    /// anything else.
    pub fn from_network(network: &str) -> Option<PassedOn> {
        let good = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        let fits = (1..=MAX_NETWORK).contains(&network.len());
        (fits && network.chars().all(good)).then(|| PassedOn(network.to_string()))
    }

    /// The network it came from.
    pub fn network(&self) -> &str {
        &self.0
    }

    /// The bytes [`PassedOn::write`] writes.
    pub(crate) fn line_len(&self) -> usize {
        "a=:\r\n".len() + NAME.len() + self.0.len()
    }

    pub(crate) fn write(&self, out: &mut dyn std::fmt::Write) -> std::fmt::Result {
        write!(out, "a={NAME}:{}\r\n", self.0)
    }
}

/// Whether the description `sdp` (its text, as heard:
/// [`crate::browse::Browser::description_of`]) is of a stream passed on
/// from another network. True for any such line, at any level and whatever
/// it names, so that a mark that cannot be read still stops a second pass.
pub fn is_passed_on(sdp: &str) -> bool {
    values(sdp).next().is_some()
}

/// The mark in the description `sdp`, if it has one that can be read.
pub fn passed_on(sdp: &str) -> Option<PassedOn> {
    values(sdp).flatten().find_map(PassedOn::from_network)
}

/// What each such line of `sdp` names, if anything.
fn values(sdp: &str) -> impl Iterator<Item = Option<&str>> {
    sdp.lines().filter_map(|line| {
        let rest = line.trim_end().strip_prefix("a=")?.strip_prefix(NAME)?;
        match rest.strip_prefix(':') {
            Some(value) => Some(Some(value.trim())),
            // Another attribute whose name only begins so.
            None => rest.is_empty().then_some(None),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_is_written_and_read_again() {
        let mark = PassedOn::from_network("0f3a-Theatre_2").unwrap();
        let mut line = String::from("v=0\r\nm=audio 5004 RTP/AVP 97\r\n");
        let before = line.len();
        mark.write(&mut line).unwrap();
        assert_eq!(&line[before..], "a=anyway-passed-on:0f3a-Theatre_2\r\n");
        assert_eq!(line.len() - before, mark.line_len());
        assert_eq!(passed_on(&line), Some(mark));
        assert!(is_passed_on(&line));
    }

    #[test]
    fn a_name_that_could_break_the_line_is_refused() {
        let long = "a".repeat(MAX_NETWORK + 1);
        for bad in ["", "a b", "a\r\na=recvonly", "é", long.as_str()] {
            assert_eq!(PassedOn::from_network(bad), None, "{bad:?}");
        }
        assert!(PassedOn::from_network(&long[1..]).is_some());
    }

    #[test]
    fn a_mark_that_cannot_be_read_is_still_a_mark() {
        for text in [
            "a=anyway-passed-on\r\n",
            "a=anyway-passed-on:\n",
            "s=x\na=anyway-passed-on:not a name\n",
        ] {
            assert!(is_passed_on(text), "{text:?}");
            assert_eq!(passed_on(text), None, "{text:?}");
        }
        for text in [
            "",
            "a=anyway-passed-onward:x\n",
            "s=a=anyway-passed-on:x\n",
            "a=recvonly\n",
        ] {
            assert!(!is_passed_on(text), "{text:?}");
        }
    }
}
