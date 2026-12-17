// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The mapping of AES67 streams to the channels of the macOS sound card,
//! from command-line flags and a TOML file, with every rule checked.
//!
//! Channels are counted from 1 in everything here, as the user types them.

use std::fmt;
use std::net::Ipv4Addr;

use paradiso::proto::text::is_hidden;
use paradiso::send_session::check_channels;
use paradiso_card_bridge::{RateMismatch, Span};
use serde::Deserialize;

/// The most channels a card has.
const MAX_CHANNEL: u32 = 256;

/// The longest channel name the card takes, in bytes of UTF-8 after
/// trimming (the plug-in's limit, `paradiso_card_layout::names`).
const MAX_NAME_BYTES: usize = 63;

/// The fewest channels a card has, in each direction.
const MIN_CARD: u32 = 2;

/// The most channels a sent stream has: what the library's
/// `check_channels` lets through (a test holds the two together).
const MAX_SEND_CHANNELS: u32 = 8;

/// Channels first to last, counted from 1, both included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RangeText")]
pub struct Range {
    pub first: u32,
    pub last: u32,
}

impl Range {
    /// How many channels it holds.
    pub fn size(&self) -> u32 {
        self.last.saturating_sub(self.first) + 1
    }

    /// The channels both ranges hold, if any.
    fn shared(&self, other: &Range) -> Option<Range> {
        let first = self.first.max(other.first);
        let last = self.last.min(other.last);
        (first <= last).then_some(Range { first, last })
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.first == self.last {
            write!(f, "{}", self.first)
        } else {
            write!(f, "{}-{}", self.first, self.last)
        }
    }
}

/// The card bridge's channels, from a range.
impl From<Range> for Span {
    fn from(range: Range) -> Span {
        Span {
            first: range.first,
            size: range.size(),
        }
    }
}

/// A range, from the card bridge's channels.
impl From<Span> for Range {
    fn from(span: Span) -> Range {
        Range {
            first: span.first,
            last: span.first + span.size.saturating_sub(1),
        }
    }
}

/// A range in a TOML file: text such as "1-8", or a single number.
#[derive(Deserialize)]
#[serde(untagged)]
enum RangeText {
    Text(String),
    Number(u32),
}

impl TryFrom<RangeText> for Range {
    type Error = MappingError;

    fn try_from(value: RangeText) -> Result<Range, MappingError> {
        match value {
            RangeText::Text(text) => parse_range(&text),
            RangeText::Number(n) => parse_range(&n.to_string()),
        }
    }
}

/// A stream received from the network onto the card's input channels.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiveMap {
    pub stream: String,
    pub channels: Range,
    #[serde(default)]
    pub names: Option<Vec<String>>,
}

/// A stream sent to the network from the card's output channels.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendMap {
    pub name: String,
    pub channels: Range,
    #[serde(default)]
    pub names: Option<Vec<String>>,
    #[serde(default)]
    pub destination: Option<Ipv4Addr>,
    #[serde(default)]
    pub port: Option<u16>,
}

impl SendMap {
    /// The card outputs it sends, from 0, in order: channels "3-4" are
    /// `[2, 3]`.
    pub fn outputs(&self) -> Vec<u16> {
        (self.channels.first..=self.channels.last)
            .map(|channel| channel.saturating_sub(1) as u16)
            .collect()
    }
}

/// Which streams sit on which channels of the card.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    #[serde(default)]
    pub inputs: Option<u32>,
    #[serde(default)]
    pub outputs: Option<u32>,
    #[serde(default, rename = "receive")]
    pub receives: Vec<ReceiveMap>,
    #[serde(default, rename = "send")]
    pub sends: Vec<SendMap>,
    /// What the card does about a stream at another rate: for the whole
    /// card (it has one rate), so not a receive's own.
    #[serde(default)]
    pub rate_mismatch: Option<MismatchText>,
}

/// `rate_mismatch` in a mapping file: "keep" or "match".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MismatchText {
    Keep,
    Match,
}

impl From<MismatchText> for RateMismatch {
    fn from(text: MismatchText) -> RateMismatch {
        match text {
            MismatchText::Keep => RateMismatch::Keep,
            MismatchText::Match => RateMismatch::Match,
        }
    }
}

/// A rule the mapping breaks. Its text is what the user reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MappingError {
    /// Text that is not a channel or a range of channels.
    BadRange(String),
    /// A range outside 1 to 256, or running backwards.
    RangeOutside { text: String },
    /// A flag that is not NAME@CHANNELS.
    BadFlag(String),
    /// The TOML file could not be read.
    Toml(String),
    /// Nothing to receive or send.
    Empty,
    /// A stream's range outside 1 to 256, or running backwards.
    StreamRangeOutside { stream: String, channels: Range },
    /// A stated card size the card cannot have.
    CardSize { side: &'static str, count: u32 },
    /// A channel name that is empty.
    EmptyChannelName { stream: String },
    /// A stream with no name.
    NoName { kind: &'static str },
    /// A stream on channels the card has not been told to have.
    BeyondCard {
        stream: String,
        channels: Range,
        side: &'static str,
        count: u32,
    },
    /// Two streams of one direction on the same channels.
    Overlap {
        first: String,
        second: String,
        shared: Range,
    },
    /// A channel name longer than the card takes.
    LongChannelName { stream: String, name: String },
    /// A channel name holding a control character (a tab, a line break...),
    /// a bidirectional override or an invisible character ([`is_hidden`]).
    ControlInChannelName { stream: String, name: String },
    /// A list of names that does not fit its range.
    NamesCount {
        stream: String,
        channels: Range,
        names: usize,
    },
    /// A sent stream with more channels than a stream may have.
    TooManyChannels { stream: String, channels: Range },
    /// A range in a NAME@CHANNELS flag that does not read, for this stream.
    FlagRange {
        stream: String,
        error: Box<MappingError>,
    },
    /// Two sent streams with one name.
    DuplicateSend(String),
}

impl fmt::Display for MappingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MappingError::BadRange(text) => write!(
                f,
                "\"{text}\" is not a channel or a range of channels (write 5 or 1-8)"
            ),
            MappingError::RangeOutside { text } => write!(
                f,
                "channels \"{text}\" are not within 1 to {MAX_CHANNEL}, first to last"
            ),
            MappingError::StreamRangeOutside { stream, channels } => write!(
                f,
                "\"{stream}\" is on channels {channels}, which are not within 1 to {MAX_CHANNEL}, first to last"
            ),
            MappingError::CardSize { side, count } => write!(
                f,
                "the card cannot have {count} {side}{}: it has {MIN_CARD} to {MAX_CHANNEL}",
                if *count == 1 { "" } else { "s" }
            ),
            MappingError::EmptyChannelName { stream } => {
                write!(f, "\"{stream}\" has a channel name that is empty")
            }
            MappingError::LongChannelName { stream, name } => write!(
                f,
                "\"{stream}\" has a channel name of {} bytes, \"{name}\"; the card takes at most {MAX_NAME_BYTES} bytes",
                name.len()
            ),
            MappingError::ControlInChannelName { stream, name } => write!(
                f,
                "\"{}\" has a channel name with a control or invisible character in it, {name:?}",
                paradiso::proto::text::shown(stream)
            ),
            MappingError::BadFlag(text) => write!(
                f,
                "\"{text}\" is not NAME@CHANNELS (for example \"Atmos 1-8@1-8\")"
            ),
            MappingError::Toml(message) => write!(f, "the mapping file is not valid: {message}"),
            MappingError::Empty => write!(
                f,
                "the mapping has no stream to receive or send: give at least one, for example \
                 --send \"Mac Out@1-2\" (the card's outputs 1-2 as a stream) or --receive \
                 \"NAME@1-2\" (a name from `paradiso discover`), or a mapping file with --file"
            ),
            MappingError::NoName { kind } => write!(f, "a {kind} has no name"),
            MappingError::BeyondCard {
                stream,
                channels,
                side,
                count,
            } => write!(
                f,
                "\"{stream}\" is on {side} channels {channels}, beyond the {count} {side}s the card is set to have"
            ),
            MappingError::Overlap {
                first,
                second,
                shared,
            } => {
                let word = if shared.size() == 1 {
                    "channel"
                } else {
                    "channels"
                };
                write!(f, "\"{first}\" and \"{second}\" both use {word} {shared}")
            }
            MappingError::NamesCount {
                stream,
                channels,
                names,
            } => write!(
                f,
                "\"{stream}\" has {names} channel names for channels {channels}, which are {}",
                channels.size()
            ),
            MappingError::TooManyChannels { stream, channels } => write!(
                f,
                "\"{stream}\" is sent from channels {channels}, but a stream has 1 to {MAX_SEND_CHANNELS} channels"
            ),
            MappingError::FlagRange { stream, error } => write!(f, "\"{stream}\": {error}"),
            MappingError::DuplicateSend(name) => {
                write!(f, "two sent streams are both named \"{name}\"")
            }
        }
    }
}

impl std::error::Error for MappingError {}

/// Reads "5" or "1-8", counted from 1.
pub fn parse_range(text: &str) -> Result<Range, MappingError> {
    let number = |part: &str| {
        let part = part.trim();
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(MappingError::BadRange(text.to_string()));
        }
        // Too many digits is out of range, not malformed.
        Ok(part.parse::<u32>().unwrap_or(u32::MAX))
    };
    let (first, last) = match text.split_once('-') {
        Some((first, last)) => (number(first)?, number(last)?),
        None => {
            let n = number(text)?;
            (n, n)
        }
    };
    if first < 1 || last > MAX_CHANNEL || first > last {
        return Err(MappingError::RangeOutside {
            text: text.to_string(),
        });
    }
    Ok(Range { first, last })
}

/// Reads "NAME@CHANNELS", split at the last '@' so a name may hold one.
pub fn parse_flag(text: &str) -> Result<(String, Range), MappingError> {
    let (name, range) = text
        .rsplit_once('@')
        .ok_or_else(|| MappingError::BadFlag(text.to_string()))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(MappingError::BadFlag(text.to_string()));
    }
    let range = parse_range(range).map_err(|error| MappingError::FlagRange {
        stream: name.to_string(),
        error: Box::new(error),
    })?;
    Ok((name.to_string(), range))
}

/// Reads a mapping file.
pub fn from_toml(text: &str) -> Result<Mapping, MappingError> {
    toml::from_str(text).map_err(|e| MappingError::Toml(e.to_string()))
}

impl Mapping {
    /// What the card does about a stream at another rate: the flag's
    /// (`--rate-mismatch`) if given, else the file's, else keep.
    pub fn rate_mismatch_with(&self, flag: Option<RateMismatch>) -> RateMismatch {
        flag.or(self.rate_mismatch.map(RateMismatch::from))
            .unwrap_or_default()
    }

    /// Adds the streams and sizes given as flags to what the file said; a
    /// size given as a flag replaces the file's.
    pub fn merge_flags(
        &mut self,
        receives: &[String],
        sends: &[String],
        inputs: Option<u32>,
        outputs: Option<u32>,
    ) -> Result<(), MappingError> {
        let mut new_receives = Vec::new();
        for flag in receives {
            let (stream, channels) = parse_flag(flag)?;
            new_receives.push(ReceiveMap {
                stream,
                channels,
                names: None,
            });
        }
        let mut new_sends = Vec::new();
        for flag in sends {
            let (name, channels) = parse_flag(flag)?;
            new_sends.push(SendMap {
                name,
                channels,
                names: None,
                destination: None,
                port: None,
            });
        }
        self.receives.extend(new_receives);
        self.sends.extend(new_sends);
        self.inputs = inputs.or(self.inputs);
        self.outputs = outputs.or(self.outputs);
        Ok(())
    }

    /// Checks every rule, naming the streams that break one.
    pub fn check(&self) -> Result<(), MappingError> {
        if self.receives.is_empty() && self.sends.is_empty() {
            return Err(MappingError::Empty);
        }
        for (side, stated) in [("input", self.inputs), ("output", self.outputs)] {
            if let Some(count) = stated {
                if !(MIN_CARD..=MAX_CHANNEL).contains(&count) {
                    return Err(MappingError::CardSize { side, count });
                }
            }
        }
        for r in &self.receives {
            check_one(
                "receive",
                &r.stream,
                r.channels,
                r.names.as_deref(),
                "input",
                self.inputs,
            )?;
        }
        for s in &self.sends {
            check_one(
                "send",
                &s.name,
                s.channels,
                s.names.as_deref(),
                "output",
                self.outputs,
            )?;
            if check_channels(s.channels.size() as u16).is_err() {
                return Err(MappingError::TooManyChannels {
                    stream: s.name.clone(),
                    channels: s.channels,
                });
            }
        }
        for (i, a) in self.receives.iter().enumerate() {
            for b in &self.receives[i + 1..] {
                if let Some(shared) = a.channels.shared(&b.channels) {
                    return Err(MappingError::Overlap {
                        first: a.stream.clone(),
                        second: b.stream.clone(),
                        shared,
                    });
                }
            }
        }
        for (i, a) in self.sends.iter().enumerate() {
            for b in &self.sends[i + 1..] {
                if a.name == b.name {
                    return Err(MappingError::DuplicateSend(a.name.clone()));
                }
                if let Some(shared) = a.channels.shared(&b.channels) {
                    return Err(MappingError::Overlap {
                        first: a.name.clone(),
                        second: b.name.clone(),
                        shared,
                    });
                }
            }
        }
        Ok(())
    }

    /// The card size to ask for, given its present size: stated sizes
    /// exactly; otherwise grow to fit, never shrink.
    pub fn card_size(&self, now: (u32, u32)) -> (u32, u32) {
        let inputs = self.inputs.unwrap_or_else(|| {
            let needed = self.receives.iter().map(|r| r.channels.last).max();
            now.0.max(needed.unwrap_or(0))
        });
        let outputs = self.outputs.unwrap_or_else(|| {
            let needed = self.sends.iter().map(|s| s.channels.last).max();
            now.1.max(needed.unwrap_or(0))
        });
        (inputs, outputs)
    }

    /// (channel from 1, name) for every mapped input channel: the given
    /// names, else "`stream n`" (the stream's name shortened to fit).
    pub fn input_names(&self) -> Vec<(u32, String)> {
        self.receives
            .iter()
            .flat_map(|r| channel_names(&r.stream, r.channels, r.names.as_deref()))
            .collect()
    }

    /// The same for the output channels.
    pub fn output_names(&self) -> Vec<(u32, String)> {
        self.sends
            .iter()
            .flat_map(|s| channel_names(&s.name, s.channels, s.names.as_deref()))
            .collect()
    }
}

/// The rules one stream must keep, whichever way it goes.
fn check_one(
    kind: &'static str,
    name: &str,
    channels: Range,
    names: Option<&[String]>,
    side: &'static str,
    stated: Option<u32>,
) -> Result<(), MappingError> {
    if name.trim().is_empty() {
        return Err(MappingError::NoName { kind });
    }
    if channels.first < 1 || channels.last > MAX_CHANNEL || channels.first > channels.last {
        return Err(MappingError::StreamRangeOutside {
            stream: name.to_string(),
            channels,
        });
    }
    if let Some(count) = stated {
        if channels.last > count {
            return Err(MappingError::BeyondCard {
                stream: name.to_string(),
                channels,
                side,
                count,
            });
        }
    }
    if let Some(names) = names {
        if names.iter().any(|n| n.trim().is_empty()) {
            return Err(MappingError::EmptyChannelName {
                stream: name.to_string(),
            });
        }
        for given in names {
            let given = given.trim();
            if given.chars().any(is_hidden) {
                return Err(MappingError::ControlInChannelName {
                    stream: name.to_string(),
                    name: given.to_string(),
                });
            }
            if given.len() > MAX_NAME_BYTES {
                return Err(MappingError::LongChannelName {
                    stream: name.to_string(),
                    name: given.to_string(),
                });
            }
        }
        if names.len() != channels.size() as usize {
            return Err(MappingError::NamesCount {
                stream: name.to_string(),
                channels,
                names: names.len(),
            });
        }
    }
    Ok(())
}

/// The given names (checked to fit the card), else names made from the
/// stream's: its control, bidirectional and invisible characters
/// ([`is_hidden`], the characters shown escaped elsewhere; an escape could
/// be cut by the length limit) become spaces and it is cut, between
/// characters, so that with the channel's number it fits the card's
/// [`MAX_NAME_BYTES`]. The number is never cut, so the names stay distinct.
fn channel_names(stream: &str, channels: Range, names: Option<&[String]>) -> Vec<(u32, String)> {
    let stream: String = stream
        .chars()
        .map(|c| if is_hidden(c) { ' ' } else { c })
        .collect();
    let fit = |suffix: &str| {
        let mut end = MAX_NAME_BYTES
            .saturating_sub(suffix.len())
            .min(stream.len());
        while !stream.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}{suffix}", stream[..end].trim())
    };
    (channels.first..=channels.last)
        .enumerate()
        .map(|(i, channel)| {
            let name = match names.and_then(|n| n.get(i)) {
                Some(given) => given.trim().to_string(),
                None if channels.size() == 1 => fit(""),
                None => fit(&format!(" {}", i + 1)),
            };
            (channel, name)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(first: u32, last: u32) -> Range {
        Range { first, last }
    }

    fn receive(stream: &str, first: u32, last: u32) -> ReceiveMap {
        ReceiveMap {
            stream: stream.into(),
            channels: range(first, last),
            names: None,
        }
    }

    fn send(name: &str, first: u32, last: u32) -> SendMap {
        SendMap {
            name: name.into(),
            channels: range(first, last),
            names: None,
            destination: None,
            port: None,
        }
    }

    fn receiving(maps: Vec<ReceiveMap>) -> Mapping {
        Mapping {
            receives: maps,
            ..Mapping::default()
        }
    }

    fn sending(maps: Vec<SendMap>) -> Mapping {
        Mapping {
            sends: maps,
            ..Mapping::default()
        }
    }

    #[test]
    fn ranges_are_read_from_one() {
        assert_eq!(parse_range("5").unwrap(), range(5, 5));
        assert_eq!(parse_range("1-8").unwrap(), range(1, 8));
        assert_eq!(parse_range("256").unwrap(), range(256, 256));
    }

    #[test]
    fn bad_ranges_are_refused() {
        for text in [
            "",
            "0",
            "8-1",
            "257",
            "1-257",
            "a",
            "1-",
            "-3",
            "1-2-3",
            "99999999999",
        ] {
            assert!(parse_range(text).is_err(), "{text:?} should be refused");
        }
    }

    #[test]
    fn a_flag_splits_at_the_last_at_sign() {
        assert_eq!(
            parse_flag("Mic@FOH@1-2").unwrap(),
            ("Mic@FOH".to_string(), range(1, 2))
        );
        assert_eq!(
            parse_flag("Atmos 1-8@1-8").unwrap(),
            ("Atmos 1-8".to_string(), range(1, 8))
        );
    }

    #[test]
    fn a_range_error_in_a_flag_names_the_stream() {
        for text in ["Atmos@0", "Atmos@8-1", "Atmos@257", "Atmos@x", "Atmos@1-"] {
            let error = parse_flag(text).unwrap_err();
            assert!(error.to_string().starts_with("\"Atmos\": "), "{error}");
        }
    }

    #[test]
    fn a_card_size_of_one_is_said_in_the_singular() {
        let error = MappingError::CardSize {
            side: "input",
            count: 1,
        };
        assert_eq!(
            error.to_string(),
            "the card cannot have 1 input: it has 2 to 256"
        );
        let error = MappingError::CardSize {
            side: "output",
            count: 300,
        };
        assert!(error
            .to_string()
            .starts_with("the card cannot have 300 outputs:"));
    }

    #[test]
    fn the_most_channels_a_send_has_is_the_librarys() {
        assert!(check_channels(MAX_SEND_CHANNELS as u16).is_ok());
        assert!(check_channels(MAX_SEND_CHANNELS as u16 + 1).is_err());
        let error = sending(vec![send("Big", 1, 9)]).check().unwrap_err();
        let most = format!("1 to {MAX_SEND_CHANNELS} channels");
        assert!(error.to_string().contains(&most), "{error}");
    }

    #[test]
    fn bad_flags_are_refused() {
        for text in ["x@", "x", "x@0", "x@8-1", "x@257", "@1-2"] {
            assert!(parse_flag(text).is_err(), "{text:?} should be refused");
        }
    }

    #[test]
    fn a_file_is_read() {
        let mapping = from_toml(
            r#"
inputs = 16
outputs = 4

[[receive]]
stream = "Atmos 1-8"
channels = "1-8"
names = ["L", "R", "C", "LFE", "Ls", "Rs", "Lb", "Rb"]

[[send]]
name = "Program"
channels = "1-2"
destination = "239.69.1.1"
port = 5004
"#,
        )
        .unwrap();
        assert_eq!(mapping.inputs, Some(16));
        assert_eq!(mapping.outputs, Some(4));
        assert_eq!(mapping.receives[0].channels, range(1, 8));
        assert_eq!(mapping.receives[0].names.as_ref().unwrap().len(), 8);
        assert_eq!(mapping.sends[0].channels, range(1, 2));
        assert_eq!(
            mapping.sends[0].destination,
            Some(Ipv4Addr::new(239, 69, 1, 1))
        );
        assert_eq!(mapping.sends[0].port, Some(5004));
        mapping.check().unwrap();
    }

    #[test]
    fn a_file_may_give_one_channel_as_a_number() {
        let mapping = from_toml("[[receive]]\nstream = \"Mic\"\nchannels = 5\n").unwrap();
        assert_eq!(mapping.receives[0].channels, range(5, 5));
    }

    #[test]
    fn unknown_keys_are_refused() {
        for (text, key) in [
            (
                "speed = 3\n[[receive]]\nstream = \"a\"\nchannels = \"1\"\n",
                "speed",
            ),
            (
                "[[receive]]\nstream = \"a\"\nchannels = \"1\"\ncolour = \"red\"\n",
                "colour",
            ),
            ("[[send]]\nname = \"a\"\nchannels = \"1\"\nttl = 4\n", "ttl"),
        ] {
            let error = from_toml(text).unwrap_err();
            assert!(error.to_string().contains(key), "{error}");
        }
    }

    #[test]
    fn bad_channels_in_a_file_are_refused() {
        for value in ["0", "257", "-3", "\"0\"", "\"-3\"", "\"1-257\"", "1.5"] {
            let text = format!("[[receive]]\nstream = \"a\"\nchannels = {value}\n");
            assert!(from_toml(&text).is_err(), "{value} should be refused");
        }
    }

    #[test]
    fn stated_sizes_must_be_two_to_256() {
        for count in [0, 1, 257, 100_000] {
            for text in [
                format!("inputs = {count}\n[[receive]]\nstream = \"a\"\nchannels = \"1\"\n"),
                format!("outputs = {count}\n[[send]]\nname = \"a\"\nchannels = \"1\"\n"),
            ] {
                let error = from_toml(&text).unwrap().check().unwrap_err();
                assert!(matches!(error, MappingError::CardSize { .. }), "{count}");
                assert!(error.to_string().contains(&count.to_string()), "{error}");
            }
            let mut mapping = receiving(vec![receive("a", 1, 1)]);
            mapping.merge_flags(&[], &[], Some(count), None).unwrap();
            assert!(matches!(
                mapping.check(),
                Err(MappingError::CardSize { side: "input", .. })
            ));
            let mut mapping = sending(vec![send("a", 1, 1)]);
            mapping.merge_flags(&[], &[], None, Some(count)).unwrap();
            assert!(matches!(
                mapping.check(),
                Err(MappingError::CardSize { side: "output", .. })
            ));
        }
        for count in [2, 256] {
            let mut mapping = receiving(vec![receive("a", 1, 1)]);
            mapping.inputs = Some(count);
            mapping.check().unwrap();
        }
    }

    #[test]
    fn channel_names_may_not_be_empty_and_are_trimmed() {
        for bad in ["", "  "] {
            let mut map = receive("A", 1, 2);
            map.names = Some(vec!["L".into(), bad.into()]);
            let error = receiving(vec![map]).check().unwrap_err();
            assert!(matches!(error, MappingError::EmptyChannelName { .. }));
            assert!(error.to_string().contains("\"A\""));
        }
        let mut map = send("B", 1, 2);
        map.names = Some(vec![" L ".into(), "R".into()]);
        let mapping = sending(vec![map]);
        mapping.check().unwrap();
        assert_eq!(mapping.output_names()[0], (1, "L".to_string()));
    }

    #[test]
    fn a_flags_stream_name_is_trimmed() {
        assert_eq!(
            parse_flag(" Atmos @1-8").unwrap(),
            ("Atmos".to_string(), range(1, 8))
        );
    }

    #[test]
    fn a_bad_range_in_a_file_is_refused() {
        assert!(from_toml("[[receive]]\nstream = \"a\"\nchannels = \"9-1\"\n").is_err());
    }

    #[test]
    fn file_and_flags_merge() {
        let mut mapping =
            from_toml("inputs = 8\n[[receive]]\nstream = \"A\"\nchannels = \"1-2\"\n").unwrap();
        mapping
            .merge_flags(
                &["B@3-4".to_string()],
                &["Out@1-2".to_string()],
                None,
                Some(4),
            )
            .unwrap();
        assert_eq!(mapping.receives.len(), 2);
        assert_eq!(mapping.receives[1], receive("B", 3, 4));
        assert_eq!(mapping.sends, vec![send("Out", 1, 2)]);
        assert_eq!(mapping.inputs, Some(8));
        assert_eq!(mapping.outputs, Some(4));
        mapping.check().unwrap();
    }

    #[test]
    fn a_send_is_the_list_of_its_card_outputs_from_0() {
        let mut mapping = from_toml("[[send]]\nname = \"Out\"\nchannels = \"1-2\"\n").unwrap();
        mapping
            .merge_flags(&[], &["NAME@3-4".to_string()], None, None)
            .unwrap();
        assert_eq!(mapping.sends[0].outputs(), [0, 1]);
        assert_eq!(mapping.sends[1].outputs(), [2, 3]);
        assert_eq!(send("One", 7, 7).outputs(), [6]);
        assert_eq!(
            send("Eight", 249, 256).outputs(),
            (248..=255).collect::<Vec<u16>>()
        );
    }

    #[test]
    fn a_size_flag_replaces_the_files() {
        let mut mapping = from_toml("inputs = 8\n").unwrap();
        mapping.merge_flags(&[], &[], Some(16), None).unwrap();
        assert_eq!(mapping.inputs, Some(16));
    }

    #[test]
    fn the_rate_mismatch_is_keep_unless_the_file_or_the_flag_says_match() {
        assert_eq!(
            Mapping::default().rate_mismatch_with(None),
            RateMismatch::Keep
        );
        let file = from_toml("rate_mismatch = \"match\"\n").unwrap();
        assert_eq!(file.rate_mismatch_with(None), RateMismatch::Match);
        // The flag replaces the file's, as a size flag does.
        assert_eq!(
            file.rate_mismatch_with(Some(RateMismatch::Keep)),
            RateMismatch::Keep
        );
        let keep = from_toml("rate_mismatch = \"keep\"\n").unwrap();
        assert_eq!(
            keep.rate_mismatch_with(Some(RateMismatch::Match)),
            RateMismatch::Match
        );
    }

    #[test]
    fn the_rate_mismatch_is_for_the_whole_card_only() {
        // Neither another value nor a receive's own.
        for text in [
            "rate_mismatch = \"resample\"\n",
            "rate_mismatch = true\n",
            "[[receive]]\nstream = \"A\"\nchannels = \"1-2\"\nrate_mismatch = \"match\"\n",
        ] {
            assert!(
                matches!(from_toml(text), Err(MappingError::Toml(_))),
                "{text}"
            );
        }
    }

    #[test]
    fn a_bad_flag_changes_nothing() {
        let mut mapping = Mapping::default();
        assert!(mapping
            .merge_flags(&["A@1".to_string()], &["bad".to_string()], Some(4), None)
            .is_err());
        assert_eq!(mapping, Mapping::default());
    }

    #[test]
    fn nothing_to_do_is_refused() {
        assert_eq!(Mapping::default().check(), Err(MappingError::Empty));
    }

    #[test]
    fn a_good_mapping_passes() {
        let mapping = Mapping {
            inputs: Some(16),
            outputs: Some(8),
            receives: vec![receive("A", 1, 8), receive("B", 9, 16)],
            sends: vec![send("X", 1, 8)],
            rate_mismatch: None,
        };
        mapping.check().unwrap();
    }

    #[test]
    fn a_range_outside_the_card_is_refused() {
        for mapping in [
            receiving(vec![receive("Atmos", 250, 257)]),
            sending(vec![send("Atmos", 0, 2)]),
            receiving(vec![receive("Atmos", 5, 3)]),
        ] {
            let error = mapping.check().unwrap_err();
            assert!(matches!(error, MappingError::StreamRangeOutside { .. }));
            assert!(error.to_string().contains("\"Atmos\""), "{error}");
        }
    }

    #[test]
    fn streams_must_fit_the_stated_sizes() {
        let mut mapping = receiving(vec![receive("Atmos", 1, 8)]);
        mapping.inputs = Some(4);
        let error = mapping.check().unwrap_err();
        assert!(matches!(error, MappingError::BeyondCard { .. }));
        let text = error.to_string();
        assert!(
            text.contains("Atmos") && text.contains("1-8") && text.contains('4'),
            "{text}"
        );

        let mut mapping = sending(vec![send("Out", 3, 4)]);
        mapping.outputs = Some(2);
        assert!(matches!(
            mapping.check(),
            Err(MappingError::BeyondCard { side: "output", .. })
        ));
        // Another direction's size does not apply.
        let mut mapping = sending(vec![send("Out", 3, 4)]);
        mapping.inputs = Some(2);
        mapping.check().unwrap();
    }

    #[test]
    fn receives_may_not_overlap() {
        let mapping = receiving(vec![receive("A", 1, 4), receive("B", 3, 6)]);
        let error = mapping.check().unwrap_err();
        assert!(matches!(error, MappingError::Overlap { .. }));
        let text = error.to_string();
        assert!(
            text.contains("\"A\"") && text.contains("\"B\"") && text.contains("3-4"),
            "{text}"
        );
        // Touching ranges are fine.
        receiving(vec![receive("A", 1, 4), receive("B", 5, 6)])
            .check()
            .unwrap();
    }

    #[test]
    fn sends_may_not_overlap() {
        let mapping = sending(vec![send("A", 1, 2), send("B", 2, 3)]);
        let error = mapping.check().unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("\"A\"") && text.contains("\"B\"") && text.contains("channel 2"),
            "{text}"
        );
    }

    #[test]
    fn a_receive_and_a_send_may_share_numbers() {
        let mapping = Mapping {
            receives: vec![receive("A", 1, 2)],
            sends: vec![send("B", 1, 2)],
            ..Mapping::default()
        };
        mapping.check().unwrap();
    }

    #[test]
    fn names_must_match_the_range() {
        let mut map = receive("A", 1, 3);
        map.names = Some(vec!["L".into(), "R".into()]);
        let error = receiving(vec![map]).check().unwrap_err();
        assert!(matches!(error, MappingError::NamesCount { names: 2, .. }));
        assert!(error.to_string().contains("\"A\""));

        let mut map = send("B", 1, 2);
        map.names = Some(vec!["L".into()]);
        assert!(matches!(
            sending(vec![map]).check(),
            Err(MappingError::NamesCount { .. })
        ));
    }

    #[test]
    fn a_sent_stream_has_at_most_eight_channels() {
        let error = sending(vec![send("Big", 1, 9)]).check().unwrap_err();
        assert!(matches!(error, MappingError::TooManyChannels { .. }));
        assert!(error.to_string().contains("\"Big\""));
        sending(vec![send("Ok", 1, 8)]).check().unwrap();
        // A received stream is not so limited by this rule.
        receiving(vec![receive("Wide", 1, 16)]).check().unwrap();
    }

    #[test]
    fn names_may_not_be_empty() {
        assert!(matches!(
            receiving(vec![receive("", 1, 2)]).check(),
            Err(MappingError::NoName { kind: "receive" })
        ));
        assert!(matches!(
            sending(vec![send("  ", 1, 2)]).check(),
            Err(MappingError::NoName { kind: "send" })
        ));
    }

    #[test]
    fn two_sends_may_not_share_a_name() {
        let error = sending(vec![send("A", 1, 2), send("A", 3, 4)])
            .check()
            .unwrap_err();
        assert_eq!(error, MappingError::DuplicateSend("A".into()));
        assert!(error.to_string().contains("\"A\""));
    }

    #[test]
    fn the_card_grows_to_fit_and_never_shrinks() {
        let mapping = receiving(vec![receive("A", 9, 16)]);
        assert_eq!(mapping.card_size((2, 2)), (16, 2));
        assert_eq!(mapping.card_size((64, 64)), (64, 64));
        let mapping = sending(vec![send("A", 1, 4)]);
        assert_eq!(mapping.card_size((2, 2)), (2, 4));
    }

    #[test]
    fn stated_sizes_are_exact() {
        let mut mapping = receiving(vec![receive("A", 1, 2)]);
        mapping.inputs = Some(8);
        assert_eq!(mapping.card_size((64, 64)), (8, 64));
        mapping.outputs = Some(2);
        assert_eq!(mapping.card_size((64, 64)), (8, 2));
    }

    #[test]
    fn channels_are_named_by_the_file_or_by_stream_and_number() {
        let mut named = receive("Mix", 1, 2);
        named.names = Some(vec!["Left".into(), "Right".into()]);
        let mapping = receiving(vec![
            named,
            receive("Atmos 1-8", 3, 5),
            receive("Mic", 9, 9),
        ]);
        assert_eq!(
            mapping.input_names(),
            vec![
                (1, "Left".to_string()),
                (2, "Right".to_string()),
                (3, "Atmos 1-8 1".to_string()),
                (4, "Atmos 1-8 2".to_string()),
                (5, "Atmos 1-8 3".to_string()),
                (9, "Mic".to_string()),
            ]
        );
        assert!(mapping.output_names().is_empty());

        let mapping = sending(vec![send("Out", 5, 6)]);
        assert_eq!(
            mapping.output_names(),
            vec![(5, "Out 1".to_string()), (6, "Out 2".to_string())]
        );
    }

    #[test]
    fn a_given_channel_name_over_63_bytes_is_refused_before_the_card() {
        let mut map = receive("Mix", 1, 2);
        map.names = Some(vec!["L".into(), "x".repeat(63)]);
        assert_eq!(receiving(vec![map.clone()]).check(), Ok(()));
        map.names = Some(vec!["L".into(), "x".repeat(64)]);
        let error = receiving(vec![map.clone()]).check().unwrap_err();
        assert!(error.to_string().contains("63 bytes"), "{error}");
        // Bytes, not characters: 32 two-byte letters are 64 bytes.
        map.names = Some(vec!["L".into(), "\u{e9}".repeat(32)]);
        assert!(receiving(vec![map.clone()]).check().is_err());
        // Trimmed first, as the plug-in trims.
        map.names = Some(vec!["L".into(), format!("  {}  ", "x".repeat(63))]);
        assert_eq!(receiving(vec![map]).check(), Ok(()));

        let mut map = send("Out", 1, 1);
        map.names = Some(vec!["y".repeat(64)]);
        assert!(sending(vec![map]).check().is_err());
    }

    #[test]
    fn a_given_channel_name_with_a_control_character_is_refused() {
        for bad in [
            "a\tb",
            "a\nb",
            "a\rb",
            "a\u{7f}b",
            "a\u{85}b",
            "a\u{202e}b",
            "a\u{200b}b",
            "a\u{feff}b",
        ] {
            let mut map = receive("Mix", 1, 2);
            map.names = Some(vec!["L".into(), bad.into()]);
            let error = receiving(vec![map]).check().unwrap_err();
            assert!(
                error.to_string().contains("control or invisible character"),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn default_names_from_a_long_stream_name_are_shortened_to_fit() {
        let long = "A very long stream name from a console that names everything at length";
        assert!(long.len() > 63);
        let mapping = receiving(vec![receive(long, 1, 12), receive(long, 13, 13)]);
        assert_eq!(mapping.check(), Ok(()));
        let names = mapping.input_names();
        assert_eq!(names.len(), 13);
        for (channel, name) in &names {
            assert!(
                name.len() <= 63,
                "{channel}: {name:?} is {} bytes",
                name.len()
            );
            assert!(!name.chars().any(char::is_control));
            assert_eq!(name.trim(), name);
        }
        // The number is kept, so the names stay distinct.
        assert!(names[0].1.ends_with(" 1"), "{}", names[0].1);
        assert!(names[11].1.ends_with(" 12"), "{}", names[11].1);
        assert!(names[0].1.starts_with("A very long stream"));
        let distinct: std::collections::HashSet<_> = names[..12].iter().map(|(_, n)| n).collect();
        assert_eq!(distinct.len(), 12);
        // One channel: the stream's name alone, shortened.
        assert_eq!(names[12].1, long[..63].trim_end());
    }

    #[test]
    fn default_names_cut_long_stream_names_between_characters() {
        let long = "\u{e9}".repeat(40); // 80 bytes
        let mapping = sending(vec![send(&long, 1, 2)]);
        assert_eq!(mapping.check(), Ok(()));
        let names = mapping.output_names();
        assert_eq!(names[0].1, format!("{} 1", "\u{e9}".repeat(30)));
        assert_eq!(names[1].1, format!("{} 2", "\u{e9}".repeat(30)));
    }

    #[test]
    fn default_names_leave_out_control_characters_of_the_stream_name() {
        let mapping = receiving(vec![receive("Mix\tA", 1, 2)]);
        assert_eq!(mapping.check(), Ok(()));
        assert_eq!(mapping.input_names()[0].1, "Mix A 1");
        // And bidirectional overrides and invisible characters, which would
        // make the name read otherwise than it is (paradiso_proto::text).
        let mapping = receiving(vec![receive("Mix\u{202e}B\u{200b}C\u{2066}", 1, 2)]);
        assert_eq!(mapping.check(), Ok(()));
        assert_eq!(mapping.input_names()[0].1, "Mix B C 1");
    }
}
