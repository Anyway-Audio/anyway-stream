// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The format-specific parameters of an audio stream (the `a=fmtp` line,
//! RFC 8866 clause 6.15) that SMPTE ST 2110 defines for it:
//!
//! * `channel-order` (ST 2110-30 clause 6.2.2, with the syntax of RFC
//!   3190): how the channels group, in the `SMPTE2110` convention and the
//!   grouping symbols of its Table 1;
//! * `TSMODE` and `TSDELAY` (ST 2110-10 clause 8.7): what the RTP
//!   timestamps stand for, and the sender's transmission delay.
//!
//! [`FormatParameters`] reads and writes them. The description is read
//! with [`crate::sdp::Sdp::format_parameters`] and written with
//! [`crate::sdp::StreamInfo::write_sdp_with`] (and
//! [`crate::sdp::Duplicates::write_sdp_with`]). A description without the
//! line is read as ST 2110 says to: every channel Undefined, and the
//! timestamps `NEW`.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use core::fmt;

/// The most groups a channel order is read with: one per channel of the
/// widest stream a description is read with (`a=rtpmap` channel counts are
/// a `u16`, but no Table 1 group is narrower than one channel, and ST
/// 2110-30's widest level carries 64). A longer order is not read.
pub const MAX_GROUPS: usize = 256;

/// The `<convention>` of a `channel-order` this module reads and writes:
/// ST 2110-30 clause 6.2.2 says it should be this.
pub const SMPTE2110: &str = "SMPTE2110";

/// A Channel Grouping of the `SMPTE2110` convention (ST 2110-30 clause
/// 6.2.2, Table 1), with its symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChannelGroup {
    /// `M`: one channel, mono.
    Mono,
    /// `DM`: two channels, dual mono (M1, M2).
    DualMono,
    /// `ST`: two channels, standard stereo (left, right).
    Stereo,
    /// `LtRt`: two channels, matrix stereo (left total, right total).
    MatrixStereo,
    /// `51`: six channels, 5.1 surround (L, R, C, LFE, Ls, Rs).
    Surround51,
    /// `71`: eight channels, 7.1 surround (L, R, C, LFE, Lss, Rss, Lrs,
    /// Rrs).
    Surround71,
    /// `222`: twenty-four channels, 22.2 surround (in the order of SMPTE
    /// ST 2036-2).
    Surround222,
    /// `SGRP`: four channels, one SDI audio group.
    SdiGroup,
    /// `Unn`: `nn` channels (1 to 64) whose grouping is undefined.
    Undefined(u8),
}

impl ChannelGroup {
    /// How many channels the group holds.
    pub fn channels(self) -> u16 {
        match self {
            ChannelGroup::Mono => 1,
            ChannelGroup::DualMono | ChannelGroup::Stereo | ChannelGroup::MatrixStereo => 2,
            ChannelGroup::Surround51 => 6,
            ChannelGroup::Surround71 => 8,
            ChannelGroup::Surround222 => 24,
            ChannelGroup::SdiGroup => 4,
            ChannelGroup::Undefined(n) => u16::from(n),
        }
    }

    /// The group a symbol of Table 1 names, written as the table writes it
    /// (`M`, `DM`, `ST`, `LtRt`, `51`, `71`, `222`, `SGRP`, or `U` and two
    /// digits from `U01` to `U64`). `None` for anything else.
    pub fn parse(symbol: &str) -> Option<ChannelGroup> {
        Some(match symbol {
            "M" => ChannelGroup::Mono,
            "DM" => ChannelGroup::DualMono,
            "ST" => ChannelGroup::Stereo,
            "LtRt" => ChannelGroup::MatrixStereo,
            "51" => ChannelGroup::Surround51,
            "71" => ChannelGroup::Surround71,
            "222" => ChannelGroup::Surround222,
            "SGRP" => ChannelGroup::SdiGroup,
            _ => {
                let digits = symbol.strip_prefix('U')?;
                if digits.len() != 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let n: u8 = digits.parse().ok()?;
                if !(1..=64).contains(&n) {
                    return None;
                }
                ChannelGroup::Undefined(n)
            }
        })
    }

    /// Whether the group is a defined one (not `Unn`).
    pub fn is_defined(self) -> bool {
        !matches!(self, ChannelGroup::Undefined(_))
    }
}

impl fmt::Display for ChannelGroup {
    /// The group's symbol, as Table 1 writes it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChannelGroup::Mono => f.write_str("M"),
            ChannelGroup::DualMono => f.write_str("DM"),
            ChannelGroup::Stereo => f.write_str("ST"),
            ChannelGroup::MatrixStereo => f.write_str("LtRt"),
            ChannelGroup::Surround51 => f.write_str("51"),
            ChannelGroup::Surround71 => f.write_str("71"),
            ChannelGroup::Surround222 => f.write_str("222"),
            ChannelGroup::SdiGroup => f.write_str("SGRP"),
            ChannelGroup::Undefined(n) => write!(f, "U{n:02}"),
        }
    }
}

/// A `channel-order` in the `SMPTE2110` convention: the stream's channels
/// as consecutive groups, first channel first (ST 2110-30 clause 6.2.2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelOrder {
    groups: Vec<ChannelGroup>,
}

/// Why a channel order was not made.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChannelOrderError {
    /// No group was given.
    Empty,
    /// A symbol is not one of Table 1's (the text given).
    Symbol(String),
    /// More than [`MAX_GROUPS`] groups.
    TooMany,
    /// Not written `SMPTE2110.(<symbol>,...)`.
    Syntax,
    /// A [`ChannelGroup::Undefined`] group of no channels or of more than
    /// 64: Table 1 has `U01` to `U64` only (the count given).
    UndefinedCount(u8),
}

impl fmt::Display for ChannelOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChannelOrderError::Empty => f.write_str("a channel order needs at least one group"),
            ChannelOrderError::Symbol(symbol) => write!(
                f,
                "`{}` is not a channel grouping symbol of SMPTE ST 2110-30 Table 1 \
                 (M, DM, ST, LtRt, 51, 71, 222, SGRP, or U01 to U64)",
                crate::text::shown(symbol)
            ),
            ChannelOrderError::TooMany => write!(f, "more than {MAX_GROUPS} channel groups"),
            ChannelOrderError::Syntax => {
                f.write_str("a channel order is written SMPTE2110.(<symbol>,<symbol>,...)")
            }
            ChannelOrderError::UndefinedCount(n) => write!(
                f,
                "an undefined group of {n} channels: SMPTE ST 2110-30 Table 1 has U01 to U64"
            ),
        }
    }
}

impl core::error::Error for ChannelOrderError {}

impl ChannelOrder {
    /// The order of the groups given, first channel first.
    pub fn new(groups: Vec<ChannelGroup>) -> Result<ChannelOrder, ChannelOrderError> {
        if groups.is_empty() {
            return Err(ChannelOrderError::Empty);
        }
        if groups.len() > MAX_GROUPS {
            return Err(ChannelOrderError::TooMany);
        }
        if let Some(&ChannelGroup::Undefined(n)) = groups
            .iter()
            .find(|g| matches!(g, ChannelGroup::Undefined(n) if !(1..=64).contains(n)))
        {
            return Err(ChannelOrderError::UndefinedCount(n));
        }
        Ok(ChannelOrder { groups })
    }

    /// Reads a list of symbols separated by commas (`ST,M,M`), with or
    /// without the convention and parentheses around it
    /// (`SMPTE2110.(ST,M,M)`): as a user or a description gives it.
    pub fn parse(text: &str) -> Result<ChannelOrder, ChannelOrderError> {
        let text = text.trim();
        let list = match text.strip_prefix(SMPTE2110) {
            Some(rest) => rest
                .strip_prefix(".(")
                .and_then(|rest| rest.strip_suffix(')'))
                .ok_or(ChannelOrderError::Syntax)?,
            None => text,
        };
        if list.is_empty() {
            return Err(ChannelOrderError::Empty);
        }
        let mut groups = Vec::new();
        for symbol in list.split(',') {
            if groups.len() == MAX_GROUPS {
                return Err(ChannelOrderError::TooMany);
            }
            let symbol = symbol.trim();
            groups.push(
                ChannelGroup::parse(symbol)
                    .ok_or_else(|| ChannelOrderError::Symbol(symbol.to_string()))?,
            );
        }
        ChannelOrder::new(groups)
    }

    /// The groups, first channel first, as declared.
    pub fn groups(&self) -> &[ChannelGroup] {
        &self.groups
    }

    /// How many channels the groups declare.
    pub fn channels(&self) -> u32 {
        self.groups.iter().map(|g| u32::from(g.channels())).sum()
    }

    /// The groups of a stream of `channels` channels as ST 2110-30 clause
    /// 6.2.2 has a receiver take them: the declared groups that the stream
    /// holds whole, in order; then, for the channels left, one Undefined
    /// group per 64 channels (or fewer, for the last). A group the stream
    /// is too narrow for is not taken, and its channels that are there are
    /// Undefined: no channel is ever taken as part of a group it does not
    /// complete.
    pub fn for_stream(&self, channels: u16) -> Vec<ChannelGroup> {
        let mut taken = Vec::new();
        let mut used = 0u16;
        for &group in &self.groups {
            match used.checked_add(group.channels()) {
                Some(end) if end <= channels => {
                    taken.push(group);
                    used = end;
                }
                _ => break,
            }
        }
        undefined_groups(channels - used, &mut taken);
        taken
    }

    /// The groups of a stream of `channels` channels with no channel order
    /// signalled: all Undefined (ST 2110-30 clause 6.2.2).
    pub fn undefined(channels: u16) -> Vec<ChannelGroup> {
        let mut groups = Vec::new();
        undefined_groups(channels, &mut groups);
        groups
    }
}

/// Appends `left` channels as Undefined groups of at most 64.
fn undefined_groups(mut left: u16, groups: &mut Vec<ChannelGroup>) {
    while left > 0 {
        let n = left.min(64);
        groups.push(ChannelGroup::Undefined(n as u8));
        left -= n;
    }
}

impl fmt::Display for ChannelOrder {
    /// `SMPTE2110.(<symbol>,...)`, as the `channel-order` parameter takes
    /// it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SMPTE2110}.(")?;
        for (i, group) in self.groups.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{group}")?;
        }
        f.write_str(")")
    }
}

/// What a stream's RTP timestamps stand for (`TSMODE`, ST 2110-10 clause
/// 8.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TimestampMode {
    /// `SAMP`: the effective sampling instant of the media.
    Sampling,
    /// `NEW`: made anew at this sender's egress from its RTP clock. What a
    /// receiver presumes when the parameter is absent.
    #[default]
    New,
    /// `PRES`: preserved from an input that did not say `SAMP`.
    Preserved,
}

impl TimestampMode {
    /// The value as clause 8.7 writes it: `SAMP`, `NEW` or `PRES`. `None`
    /// for anything else.
    pub fn parse(value: &str) -> Option<TimestampMode> {
        match value {
            "SAMP" => Some(TimestampMode::Sampling),
            "NEW" => Some(TimestampMode::New),
            "PRES" => Some(TimestampMode::Preserved),
            _ => None,
        }
    }
}

impl fmt::Display for TimestampMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TimestampMode::Sampling => "SAMP",
            TimestampMode::New => "NEW",
            TimestampMode::Preserved => "PRES",
        })
    }
}

/// The parameters of an `a=fmtp` line this module knows, read from or to
/// be written to a description. Others are left out when read and never
/// written. The default is none of them: no line is written.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct FormatParameters {
    /// `channel-order` (ST 2110-30 clause 6.2.2), in the `SMPTE2110`
    /// convention. A `channel-order` in another convention is read as
    /// none.
    pub channel_order: Option<ChannelOrder>,
    /// `TSMODE` (ST 2110-10 clause 8.7), when given.
    pub timestamp_mode: Option<TimestampMode>,
    /// `TSDELAY`: the sender's transmission delay, in microseconds (ST
    /// 2110-10 clauses 7.8 and 8.7), when given.
    pub timestamp_delay_us: Option<u32>,
    /// `MAXUDP`: the largest UDP datagram in the stream, in octets, when
    /// it may be over 1,460 (ST 2110-10 clauses 6.4 and 8.6). Written
    /// when given, as given: this library's sender never sends datagrams
    /// over 1,460 octets, so it has no need to give it.
    pub max_udp: Option<u16>,
}

impl FormatParameters {
    /// Whether there is nothing to write.
    pub fn is_empty(&self) -> bool {
        self.channel_order.is_none()
            && self.timestamp_mode.is_none()
            && self.timestamp_delay_us.is_none()
            && self.max_udp.is_none()
    }

    /// The timestamp mode a receiver takes: as given, or `NEW` when the
    /// parameter is absent or not one of clause 8.7's values (clause 8.7).
    pub fn timestamp_mode_or_default(&self) -> TimestampMode {
        self.timestamp_mode.unwrap_or_default()
    }

    /// The largest UDP datagram a receiver should expect: `MAXUDP` as
    /// given, or the Standard UDP Size Limit of 1,460 octets when it is
    /// absent (clause 8.6).
    pub fn max_udp_or_default(&self) -> u16 {
        self.max_udp.unwrap_or(1460)
    }

    /// The stream's channel groups: [`ChannelOrder::for_stream`] of the
    /// order given, or all Undefined with none.
    pub fn channel_groups(&self, channels: u16) -> Vec<ChannelGroup> {
        match &self.channel_order {
            Some(order) => order.for_stream(channels),
            None => ChannelOrder::undefined(channels),
        }
    }

    /// Reads the parameters of an `a=fmtp` value after its format (the
    /// payload type and its space taken off): `name=value` pairs separated
    /// by `;` (with or without spaces). A pair this module does not know,
    /// or whose value does not read, is left out; the first of a name
    /// counts. Never fails.
    pub fn parse(parameters: &str) -> FormatParameters {
        let mut read = FormatParameters::default();
        let (mut order, mut mode, mut delay, mut max) = (false, false, false, false);
        for pair in parameters.split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            // RFC 3190 and ST 2110 write the names in these cases; they
            // are compared without case, as receivers tend to.
            if name.eq_ignore_ascii_case("channel-order") && !order {
                order = true;
                if value.starts_with(SMPTE2110) {
                    read.channel_order = ChannelOrder::parse(value).ok();
                }
            } else if name.eq_ignore_ascii_case("TSMODE") && !mode {
                mode = true;
                read.timestamp_mode = TimestampMode::parse(value);
            } else if name.eq_ignore_ascii_case("TSDELAY") && !delay {
                delay = true;
                read.timestamp_delay_us = value.parse().ok();
            } else if name.eq_ignore_ascii_case("MAXUDP") && !max {
                max = true;
                read.max_udp = value.parse().ok();
            }
        }
        read
    }
}

impl fmt::Display for FormatParameters {
    /// The parameters as an `a=fmtp` line carries them after its format:
    /// `channel-order=...; TSMODE=...; TSDELAY=...; MAXUDP=...`, those
    /// given, in that order. Empty when there are none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        let mut separate = |f: &mut fmt::Formatter<'_>| {
            let was = first;
            first = false;
            if was {
                Ok(())
            } else {
                f.write_str("; ")
            }
        };
        if let Some(order) = &self.channel_order {
            separate(f)?;
            write!(f, "channel-order={order}")?;
        }
        if let Some(mode) = self.timestamp_mode {
            separate(f)?;
            write!(f, "TSMODE={mode}")?;
        }
        if let Some(delay) = self.timestamp_delay_us {
            separate(f)?;
            write!(f, "TSDELAY={delay}")?;
        }
        if let Some(max) = self.max_udp {
            separate(f)?;
            write!(f, "MAXUDP={max}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_symbol_of_table_1_reads_back_as_written_with_its_channel_count() {
        let table = [
            ("M", 1),
            ("DM", 2),
            ("ST", 2),
            ("LtRt", 2),
            ("51", 6),
            ("71", 8),
            ("222", 24),
            ("SGRP", 4),
            ("U01", 1),
            ("U02", 2),
            ("U10", 10),
            ("U64", 64),
        ];
        for (symbol, channels) in table {
            let group = ChannelGroup::parse(symbol).unwrap_or_else(|| panic!("{symbol}"));
            assert_eq!(group.channels(), channels, "{symbol}");
            assert_eq!(group.to_string(), symbol);
        }
        // Not symbols: wrong case, no leading zero, out of range, unknown.
        for bad in [
            "st", "m", "U2", "U00", "U65", "U100", "U0x", "51.1", "", "LTRT",
        ] {
            assert_eq!(ChannelGroup::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_examples_of_clause_6_2_2_read_and_write_back() {
        for text in ["SMPTE2110.(51,ST)", "SMPTE2110.(M,M,M,M,ST,U02)"] {
            let order = ChannelOrder::parse(text).unwrap();
            assert_eq!(order.to_string(), text);
        }
        let order = ChannelOrder::parse("SMPTE2110.(M,M,M,M,ST,U02)").unwrap();
        assert_eq!(order.channels(), 8);
        assert_eq!(order.groups()[4], ChannelGroup::Stereo);
        // A list alone, as a user gives one.
        assert_eq!(
            ChannelOrder::parse("51, ST").unwrap().to_string(),
            "SMPTE2110.(51,ST)"
        );
    }

    #[test]
    fn a_malformed_channel_order_is_refused_with_its_reason() {
        assert_eq!(ChannelOrder::parse(""), Err(ChannelOrderError::Empty));
        assert_eq!(
            ChannelOrder::parse("SMPTE2110.()"),
            Err(ChannelOrderError::Empty)
        );
        assert_eq!(
            ChannelOrder::parse("SMPTE2110.ST"),
            Err(ChannelOrderError::Syntax)
        );
        assert_eq!(
            ChannelOrder::parse("ST,XX"),
            Err(ChannelOrderError::Symbol("XX".into()))
        );
        let long = vec!["M"; MAX_GROUPS + 1].join(",");
        assert_eq!(ChannelOrder::parse(&long), Err(ChannelOrderError::TooMany));
        assert!(ChannelOrder::parse(&vec!["M"; MAX_GROUPS].join(",")).is_ok());
    }

    /// Clause 6.2.2: no `channel-order`, every channel Undefined; channels
    /// the order does not declare, Undefined; and (this library's reading)
    /// a group the stream is too narrow for is not taken.
    #[test]
    fn channels_not_declared_are_undefined() {
        use ChannelGroup::*;
        assert_eq!(ChannelOrder::undefined(2), [Undefined(2)]);
        assert_eq!(ChannelOrder::undefined(64), [Undefined(64)]);
        assert_eq!(ChannelOrder::undefined(80), [Undefined(64), Undefined(16)]);
        assert!(ChannelOrder::undefined(0).is_empty());

        let order = ChannelOrder::parse("51,ST").unwrap();
        // As declared.
        assert_eq!(order.for_stream(8), [Surround51, Stereo]);
        // Wider than declared: the rest Undefined.
        assert_eq!(order.for_stream(12), [Surround51, Stereo, Undefined(4)]);
        // Narrower: the stereo pair is cut, so its one channel is Undefined.
        assert_eq!(order.for_stream(7), [Surround51, Undefined(1)]);
        assert_eq!(order.for_stream(4), [Undefined(4)]);

        let none = FormatParameters::default();
        assert_eq!(none.channel_groups(3), [Undefined(3)]);
    }

    #[test]
    fn parameters_read_as_clause_8_7_and_6_2_2_give_them_and_defaults_otherwise() {
        let read =
            FormatParameters::parse("channel-order=SMPTE2110.(ST); TSMODE=SAMP; TSDELAY=1250");
        assert_eq!(read.channel_order, Some(ChannelOrder::parse("ST").unwrap()));
        assert_eq!(read.timestamp_mode, Some(TimestampMode::Sampling));
        assert_eq!(read.timestamp_delay_us, Some(1250));
        assert_eq!(read.max_udp, None);
        assert_eq!(read.max_udp_or_default(), 1460);

        // Absent: NEW (clause 8.7); a value not of clause 8.7, likewise.
        let absent = FormatParameters::parse("");
        assert_eq!(absent.timestamp_mode, None);
        assert_eq!(absent.timestamp_mode_or_default(), TimestampMode::New);
        let odd = FormatParameters::parse("TSMODE=LATER");
        assert_eq!(odd.timestamp_mode_or_default(), TimestampMode::New);

        // No spaces, other parameters, another convention, MAXUDP, and
        // the first of a name counting.
        let mixed = FormatParameters::parse(
            "foo=1;channel-order=DV.(1,2);TSMODE=PRES;TSMODE=NEW;MAXUDP=8960;bare",
        );
        assert_eq!(mixed.channel_order, None);
        assert_eq!(mixed.timestamp_mode, Some(TimestampMode::Preserved));
        assert_eq!(mixed.max_udp_or_default(), 8960);
    }

    #[test]
    fn parameters_are_written_in_a_fixed_order_and_read_back_equal() {
        let mut written = FormatParameters::default();
        assert!(written.is_empty());
        assert_eq!(written.to_string(), "");
        written.timestamp_delay_us = Some(1000);
        assert_eq!(written.to_string(), "TSDELAY=1000");
        written.timestamp_mode = Some(TimestampMode::New);
        written.channel_order = Some(ChannelOrder::parse("M,M,U06").unwrap());
        let text = written.to_string();
        assert_eq!(
            text,
            "channel-order=SMPTE2110.(M,M,U06); TSMODE=NEW; TSDELAY=1000"
        );
        assert_eq!(FormatParameters::parse(&text), written);
        written.max_udp = Some(8960);
        let text = written.to_string();
        assert!(text.ends_with("; TSDELAY=1000; MAXUDP=8960"), "{text}");
        assert_eq!(FormatParameters::parse(&text), written);
        let only = FormatParameters {
            max_udp: Some(1500),
            ..FormatParameters::default()
        };
        assert!(!only.is_empty());
        assert_eq!(only.to_string(), "MAXUDP=1500");
    }

    /// Table 1: an undefined group is `U01` to `U64`; one of no channels
    /// or of more is refused when built, as when read.
    #[test]
    fn an_undefined_group_is_of_1_to_64_channels() {
        for n in [1, 2, 64] {
            assert!(ChannelOrder::new(vec![ChannelGroup::Undefined(n)]).is_ok());
        }
        for n in [0, 65, 80, 255] {
            let error = ChannelOrder::new(vec![ChannelGroup::Stereo, ChannelGroup::Undefined(n)])
                .unwrap_err();
            assert_eq!(error, ChannelOrderError::UndefinedCount(n));
            assert!(error.to_string().contains("U01 to U64"), "{error}");
        }
        assert!(ChannelOrder::parse("U00").is_err());
        assert!(ChannelOrder::parse("U65").is_err());
    }
}
