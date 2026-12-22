// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Session descriptions (RFC 4566) with the clock attributes AES67 relies
//! on (RFC 7273): `ts-refclk` names the reference clock and `mediaclk` ties
//! RTP timestamps to it.
//!
//! [`Sdp`] is the description as written. [`StreamInfo`] is the view a
//! receiver needs of one audio stream, and can be turned back into SDP.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use core::fmt;
use core::net::Ipv4Addr;

use crate::fmtp::FormatParameters;
use crate::pcm::Encoding;
use crate::ptp::ClockIdentity;
use crate::text::shown;

/// Why a session description could not be read; the text says what was wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdpError(pub String);

impl fmt::Display for SdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // It may quote what it read: shown escaped.
        write!(f, "SDP: {}", shown(&self.0))
    }
}

impl core::error::Error for SdpError {}

/// The most media sections a description may have. AES67 sessions have
/// one, or two for a redundant pair (ST 2022-7); RAVENNA allows a few
/// more. Each becomes a [`StreamInfo`] holding a copy of the session's
/// name, so this, with [`MAX_NAME_LEN`], bounds what one description from
/// the network can make: a description with more is refused.
pub const MAX_MEDIA: usize = 16;
/// The longest session name (`s=`) taken, in bytes. Names devices give
/// are tens of bytes (Dante's at most 31); a description with a longer one
/// is refused.
pub const MAX_NAME_LEN: usize = 1024;
/// The highest sample rate a stream may state: RAVENNA's DXD rate (it also
/// uses 352.8 kHz). AES67 uses 44.1, 48 and 96 kHz. A stream stating more
/// is not offered: [`Sdp::streams`] leaves it out, and [`Sdp::left_out`]
/// says so.
pub const MAX_SAMPLE_RATE: u32 = 384_000;
/// The most a receiver's buffer for one stream may take, as
/// [`ring_bytes`] reckons it: 64 MiB. Receivers hold up to a second of a
/// stream, so its memory grows with rate times channels, both stated by
/// the network: 256 channels at 48 kHz, 128 at 96 kHz, 64 at 192 kHz, 32
/// at 352.8 or 384 kHz. A stream that would take more is left out as
/// [`MAX_SAMPLE_RATE`]'s are.
pub const MAX_RING_BYTES: u64 = 64 << 20;

/// The most characters of a transport profile [`LeftOut::profile`] keeps.
pub const MAX_PROFILE_LEN: usize = 48;

/// The most characters of an encoding name [`LeftOut::encoding`] keeps.
const MAX_ENCODING_LEN: usize = 48;

/// The bytes of samples a receive buffer holding one second of a stream
/// takes: the rate rounded up to a power of two frames (at least 64), a
/// 32-bit word per channel each. (Each frame also has a flag byte, a
/// quarter more at most, for one channel.)
pub fn ring_bytes(sample_rate: u32, channels: u16) -> u64 {
    u64::from(sample_rate.max(64)).next_power_of_two() * 4 * u64::from(channels)
}

/// Why a stream is left out: which limit it passed, or that it is
/// protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Limit {
    /// [`MAX_SAMPLE_RATE`].
    SampleRate,
    /// [`MAX_RING_BYTES`].
    RingBytes,
    /// The stream is protected (SRTP, RFC 3711), or says it is: its media
    /// line names a secure profile (`RTP/SAVP`, `RTP/SAVPF`, ...), or its
    /// description carries an `a=crypto` (RFC 4568) or `a=key-mgmt`
    /// (RFC 4567) line. Its payloads are encrypted, and this crate cannot
    /// decrypt them; played as audio they would be full-scale noise. Its
    /// rate and channels are as stated, and no limit is checked.
    Protected,
    /// The media line names a transport profile other than `RTP/AVP` that
    /// is not a secure one (`RTP/AVPF`, say): not one this crate reads.
    /// [`LeftOut::profile`] names it.
    Profile,
    /// The `rtpmap` encoding name is not one this crate reads
    /// ([`Encoding::from_name`]): `L32`, say, or another maker's own.
    /// [`LeftOut::encoding`] names it. Its rate and channels are as stated,
    /// and no other limit is checked.
    Encoding,
}

/// An audio stream a description offers that is not taken ([`Sdp::left_out`]):
/// it is over a limit, it is protected ([`Limit::Protected`]), or its
/// profile or encoding is not one this crate reads ([`Limit::Profile`],
/// [`Limit::Encoding`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeftOut {
    /// The session's name, as it came.
    pub name: String,
    /// The session id of the description's origin.
    pub session_id: u64,
    /// The media section's port.
    pub port: u16,
    /// The stream's sample rate, in hertz.
    pub sample_rate: u32,
    /// The stream's channel count.
    pub channels: u16,
    /// The limit it passed, or [`Limit::Protected`], [`Limit::Profile`] or
    /// [`Limit::Encoding`].
    pub limit: Limit,
    /// The media line's transport profile as written, cut to
    /// [`MAX_PROFILE_LEN`] characters.
    pub profile: String,
    /// The `rtpmap` encoding name as written (`L24`, `L32`), whether or not
    /// it is one this crate reads, cut to 48 characters.
    pub encoding: String,
}

impl fmt::Display for LeftOut {
    /// `"name" (port P) left out: over the limit: ...` (or `left out:
    /// protected (SRTP): this build cannot read it`, or `left out:
    /// encoding "L32" is one this build cannot read`), the name shown
    /// escaped.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.limit == Limit::Encoding {
            return write!(
                f,
                "\"{}\" (port {}) left out: encoding \"{}\" is one this build cannot read",
                shown(&self.name),
                self.port,
                shown(&self.encoding)
            );
        }
        if self.limit == Limit::Profile {
            return write!(
                f,
                "\"{}\" (port {}) left out: transport profile \"{}\" is one this build cannot read",
                shown(&self.name),
                self.port,
                shown(&self.profile)
            );
        }
        if self.limit == Limit::Protected {
            return write!(
                f,
                "\"{}\" (port {}) left out: protected (SRTP): this build cannot read it",
                shown(&self.name),
                self.port
            );
        }
        write!(
            f,
            "\"{}\" (port {}) left out: over the limit: ",
            shown(&self.name),
            self.port
        )?;
        match self.limit {
            Limit::Protected | Limit::Profile | Limit::Encoding => Ok(()),
            Limit::SampleRate => write!(f, "{} Hz, over {MAX_SAMPLE_RATE} Hz", self.sample_rate),
            Limit::RingBytes => write!(
                f,
                "{} Hz and {} channels need a {:.1} MiB receive buffer, over {} MiB",
                self.sample_rate,
                self.channels,
                ring_bytes(self.sample_rate, self.channels) as f64 / (1 << 20) as f64,
                MAX_RING_BYTES >> 20
            ),
        }
    }
}

fn err<T>(message: impl Into<String>) -> Result<T, SdpError> {
    Err(SdpError(message.into()))
}

/// The `o=` line: who made the description, and which version of it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Origin {
    /// The username (`-` when there is none).
    pub username: String,
    /// The session id.
    pub session_id: u64,
    /// The session version, raised when the description changes.
    pub session_version: u64,
    /// The address of the host that made it, as text.
    pub address: String,
}

/// A `c=` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Connection {
    /// The connection address.
    pub address: Ipv4Addr,
    /// The multicast time to live, if the line gives one.
    pub ttl: Option<u8>,
}

/// An `a=` line.
///
/// Its `Debug` output leaves out the keys of an `a=crypto` line (RFC
/// 4568 `inline:` key and salt), so that a description printed for
/// diagnosis does not give them away.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Attribute {
    /// The attribute's name.
    pub name: String,
    /// The attribute's value, if it has one.
    pub value: Option<String>,
}

impl fmt::Debug for Attribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match &self.value {
            Some(v) if self.name.eq_ignore_ascii_case("crypto") => Some(without_inline_keys(v)),
            other => other.clone(),
        };
        f.debug_struct("Attribute")
            .field("name", &self.name)
            .field("value", &value)
            .finish()
    }
}

/// Description text with each `inline:` key and salt of its `a=crypto`
/// lines replaced by `<redacted>`, as [`without_inline_keys`] does: for
/// `Debug` output of types that hold a description as text.
pub(crate) fn text_without_inline_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let crypto = line
            .get(..9)
            .is_some_and(|start| start.eq_ignore_ascii_case("a=crypto:"));
        if crypto {
            out.push_str(&without_inline_keys(line));
        } else {
            out.push_str(line);
        }
    }
    out
}

/// `value` of an `a=crypto` line with each `inline:` key and salt (RFC
/// 4568 6.1, up to its `|` lifetime, `;` or the next blank) replaced by
/// `<redacted>`.
fn without_inline_keys(value: &str) -> String {
    const INLINE: &str = "inline:";
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest
        .as_bytes()
        .windows(INLINE.len())
        .position(|w| w.eq_ignore_ascii_case(INLINE.as_bytes()))
    {
        out.push_str(&rest[..at + INLINE.len()]);
        rest = &rest[at + INLINE.len()..];
        let end = rest
            .find(|c: char| c == '|' || c == ';' || c.is_whitespace())
            .unwrap_or(rest.len());
        out.push_str("<redacted>");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// An `m=` section: one media stream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Media {
    /// The media type (`audio`).
    pub kind: String,
    /// The port.
    pub port: u16,
    /// The transport protocol (`RTP/AVP`).
    pub protocol: String,
    /// The payload type numbers, as text.
    pub formats: Vec<String>,
    /// The section's `i=` line.
    pub info: Option<String>,
    /// The section's own `c=` line.
    pub connection: Option<Connection>,
    /// The section's `a=` lines, in order.
    pub attributes: Vec<Attribute>,
}

/// A parsed session description (RFC 4566).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sdp {
    /// The `o=` line.
    pub origin: Origin,
    /// The session name (`s=`).
    pub name: String,
    /// The session's `i=` line.
    pub info: Option<String>,
    /// The session-level `c=` line.
    pub connection: Option<Connection>,
    /// The session-level `a=` lines, in order.
    pub attributes: Vec<Attribute>,
    /// The `m=` sections, in order.
    pub media: Vec<Media>,
}

fn find<'a>(attributes: &'a [Attribute], name: &str) -> Option<&'a Attribute> {
    attributes.iter().find(|a| a.name == name)
}

fn parse_connection(value: &str) -> Result<Connection, SdpError> {
    let mut fields = value.split_whitespace();
    let (net, kind, address) = (fields.next(), fields.next(), fields.next());
    if net != Some("IN") || kind != Some("IP4") {
        return err(format!("unsupported connection `{value}` (only IN IP4)"));
    }
    let mut parts = address.unwrap_or("").split('/');
    let address = parts
        .next()
        .and_then(|a| a.parse().ok())
        .ok_or_else(|| SdpError(format!("bad connection address in `{value}`")))?;
    let ttl = parts.next().and_then(|t| t.parse().ok());
    Ok(Connection { address, ttl })
}

impl Sdp {
    /// Reads a session description from text.
    pub fn parse(text: &str) -> Result<Sdp, SdpError> {
        let mut version_seen = false;
        let mut origin = None;
        let mut name = String::new();
        let mut info = None;
        let mut connection = None;
        let mut attributes = Vec::new();
        let mut media: Vec<Media> = Vec::new();

        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return err(format!("line without `=`: `{line}`"));
            };
            match key {
                "v" => {
                    if value.trim() != "0" {
                        return err(format!("version `{value}`, expected 0"));
                    }
                    version_seen = true;
                }
                "o" => {
                    let f: Vec<&str> = value.split_whitespace().collect();
                    if f.len() != 6 {
                        return err(format!("origin needs six fields: `{value}`"));
                    }
                    let number = |s: &str| {
                        s.parse::<u64>()
                            .map_err(|_| SdpError(format!("bad origin number `{s}`")))
                    };
                    origin = Some(Origin {
                        username: f[0].to_string(),
                        session_id: number(f[1])?,
                        session_version: number(f[2])?,
                        address: f[5].to_string(),
                    });
                }
                "s" => {
                    if value.len() > MAX_NAME_LEN {
                        return err(format!(
                            "session name of {} bytes, more than {MAX_NAME_LEN}",
                            value.len()
                        ));
                    }
                    name = value.to_string()
                }
                "i" => match media.last_mut() {
                    Some(m) => m.info = Some(value.to_string()),
                    None => info = Some(value.to_string()),
                },
                "c" => {
                    let c = parse_connection(value)?;
                    match media.last_mut() {
                        Some(m) => m.connection = Some(c),
                        None => connection = Some(c),
                    }
                }
                "m" => {
                    if media.len() >= MAX_MEDIA {
                        return err(format!("more than {MAX_MEDIA} media sections"));
                    }
                    let f: Vec<&str> = value.split_whitespace().collect();
                    if f.len() < 4 {
                        return err(format!("media line too short: `{value}`"));
                    }
                    let port = f[1]
                        .split('/')
                        .next()
                        .and_then(|p| p.parse().ok())
                        .ok_or_else(|| SdpError(format!("bad media port `{}`", f[1])))?;
                    media.push(Media {
                        kind: f[0].to_string(),
                        port,
                        protocol: f[2].to_string(),
                        formats: f[3..].iter().map(|s| s.to_string()).collect(),
                        info: None,
                        connection: None,
                        attributes: Vec::new(),
                    });
                }
                "a" => {
                    let attribute = match value.split_once(':') {
                        Some((n, v)) => Attribute {
                            name: n.to_string(),
                            value: Some(v.to_string()),
                        },
                        None => Attribute {
                            name: value.to_string(),
                            value: None,
                        },
                    };
                    match media.last_mut() {
                        Some(m) => m.attributes.push(attribute),
                        None => attributes.push(attribute),
                    }
                }
                _ => {}
            }
        }

        if !version_seen {
            return err("missing v= line");
        }
        let origin = origin.ok_or_else(|| SdpError("missing o= line".into()))?;
        Ok(Sdp {
            origin,
            name,
            info,
            connection,
            attributes,
            media,
        })
    }

    /// The audio streams this description offers that use an encoding this
    /// crate handles. Other media sections are skipped, as are streams of
    /// no channels or of a rate of 0, and those over a limit
    /// ([`MAX_SAMPLE_RATE`], [`MAX_RING_BYTES`]) and protected ones
    /// ([`Limit::Protected`]), which [`Sdp::left_out`] gives.
    pub fn streams(&self) -> Vec<StreamInfo> {
        self.media
            .iter()
            .filter_map(|m| self.stream(m)?.ok())
            .collect()
    }

    /// The audio streams this description offers that are left out of
    /// [`Sdp::streams`] for being over a limit or protected, or for a
    /// profile or an encoding this crate does not read, to be said rather
    /// than dropped without a word. (A section whose `rtpmap` cannot be
    /// read at all, or states no channels or a rate of 0, is in neither.)
    pub fn left_out(&self) -> Vec<LeftOut> {
        self.media
            .iter()
            .filter_map(|m| self.stream(m)?.err())
            .collect()
    }

    /// The sources an include-mode source filter (RFC 4570,
    /// `a=source-filter: incl IN IP4 <group> <sources>`) allows for
    /// `group`, in the order given and without repeats.
    ///
    /// As RFC 4570 section 3.1 says, a media-level filter that covers
    /// `group` (on a media section whose connection address is `group`)
    /// completely overrides a session-level one: the session-level lines
    /// are read only when no media-level line covers `group`.
    ///
    /// `Some` only when the description has such a filter for `group` and
    /// every filter line that applies to it is an include filter naming
    /// IPv4 addresses (not host names), so that a receiver can join the
    /// group for exactly those sources. `None` for no filter, for any
    /// `excl` filter on the group, for a source named by host name, and
    /// for a line that cannot be read: a receiver then does as it does for
    /// a description without a filter. A line for another group, or for a
    /// network or address type other than `IN IP4` (or `*`), is not one
    /// that applies. [`StreamInfo::source`] does not tell these apart.
    pub fn include_sources(&self, group: Ipv4Addr) -> Option<Vec<Ipv4Addr>> {
        let covers = |a: &&Attribute| {
            let mut words = a.value.as_deref().unwrap_or("").split_whitespace();
            let (_, net, kind, destination) =
                (words.next(), words.next(), words.next(), words.next());
            net == Some("IN")
                && matches!(kind, Some("IP4" | "*"))
                && (destination == Some("*")
                    || destination.and_then(|d| d.parse().ok()) == Some(group))
        };
        let media_level: Vec<&Attribute> = self
            .media
            .iter()
            .filter(|m| m.connection.or(self.connection).map(|c| c.address) == Some(group))
            .flat_map(|m| m.attributes.iter())
            .filter(|a| a.name == "source-filter")
            .filter(covers)
            .collect();
        let lines = if media_level.is_empty() {
            self.attributes
                .iter()
                .filter(|a| a.name == "source-filter")
                .filter(covers)
                .collect()
        } else {
            media_level
        };
        let mut sources: Vec<Ipv4Addr> = Vec::new();
        for line in lines {
            let mut words = line.value.as_deref().unwrap_or("").split_whitespace();
            if words.next() != Some("incl") {
                return None;
            }
            // Past the network type, address type and destination.
            for word in words.skip(3) {
                let source: Ipv4Addr = word.parse().ok()?;
                if !sources.contains(&source) {
                    sources.push(source);
                }
            }
        }
        (!sources.is_empty()).then_some(sources)
    }

    fn stream(&self, media: &Media) -> Option<Result<StreamInfo, LeftOut>> {
        self.stream_seeing(media, false)
    }

    /// [`Sdp::stream`]; with `see_protected`, a section on `RTP/AVP` or
    /// `RTP/SAVP` is read whether or not it is protected (the other limits
    /// still hold), for [`Sdp::protected_streams`] and [`Sdp::media_of`].
    fn stream_seeing(
        &self,
        media: &Media,
        see_protected: bool,
    ) -> Option<Result<StreamInfo, LeftOut>> {
        if media.kind != "audio" {
            return None;
        }
        let attribute = |name: &str| {
            find(&media.attributes, name)
                .or_else(|| find(&self.attributes, name))
                .and_then(|a| a.value.as_deref())
        };

        let payload_type: u8 = media.formats.first()?.parse().ok()?;
        // rtpmap:<pt> <encoding>/<rate>[/<channels>]
        let rtpmap = media.attributes.iter().find_map(|a| {
            let value = (a.name == "rtpmap").then_some(a.value.as_deref()?)?;
            let (pt, format) = value.split_once(' ')?;
            (pt.parse::<u8>().ok()? == payload_type).then_some(format.trim())
        })?;
        let mut parts = rtpmap.split('/');
        let encoding_name = parts.next()?;
        let sample_rate: u32 = parts.next()?.parse().ok()?;
        let channels: u16 = match parts.next() {
            Some(c) => c.parse().ok()?,
            None => 1,
        };
        if sample_rate == 0 || channels == 0 {
            return None;
        }
        let left_out = |limit| LeftOut {
            name: self.name.clone(),
            session_id: self.origin.session_id,
            port: media.port,
            sample_rate,
            channels,
            limit,
            profile: media.protocol.chars().take(MAX_PROFILE_LEN).collect(),
            encoding: encoding_name.chars().take(MAX_ENCODING_LEN).collect(),
        };
        // An encoding this crate does not read is said first, whatever else
        // holds: no key and no profile would make its samples readable, and
        // the reason is then the same however the section is looked at.
        let Some(encoding) = Encoding::from_name(encoding_name) else {
            return Some(Err(left_out(Limit::Encoding)));
        };
        // Protected: encrypted payloads this crate cannot read: a secure
        // profile (`...SAVP...`), or crypto lines on any profile, as RFC
        // 4568 says an endpoint that does not understand `a=crypto` "will
        // not correctly process the particular media stream". Any other
        // profile than `RTP/AVP` is not one this crate reads.
        let crypto = media.attributes.iter().chain(&self.attributes).any(|a| {
            a.name.eq_ignore_ascii_case("crypto") || a.name.eq_ignore_ascii_case("key-mgmt")
        });
        let plain = media.protocol.eq_ignore_ascii_case("RTP/AVP");
        let secure = media.protocol.to_ascii_uppercase().contains("SAVP");
        let srtp = media.protocol.eq_ignore_ascii_case(SECURE_PROFILE);
        let limit = if see_protected {
            if !(plain || srtp) {
                Some(Limit::Profile)
            } else if sample_rate > MAX_SAMPLE_RATE {
                Some(Limit::SampleRate)
            } else if ring_bytes(sample_rate, channels) > MAX_RING_BYTES {
                Some(Limit::RingBytes)
            } else {
                None
            }
        } else if crypto || secure {
            Some(Limit::Protected)
        } else if !plain {
            Some(Limit::Profile)
        } else if sample_rate > MAX_SAMPLE_RATE {
            Some(Limit::SampleRate)
        } else if ring_bytes(sample_rate, channels) > MAX_RING_BYTES {
            Some(Limit::RingBytes)
        } else {
            None
        };
        if let Some(limit) = limit {
            return Some(Err(left_out(limit)));
        }

        // A packet time of no frames, or of more than a second, is not
        // believed, and one not given is not known: the packet every
        // AES67 device sends and receives is taken instead (AES67-2023
        // 7.2.1), "1 millisecond" as AES67 counts it: 48 frames at 48 kHz
        // and at 44.1 kHz (where a millisecond would be 44), twice that at
        // twice either rate. At a rate of neither family, a millisecond.
        let required = [48_000, 44_100]
            .iter()
            .find(|base| sample_rate % **base == 0)
            .map_or(sample_rate / 1000, |base| 48 * (sample_rate / base));
        let frames_per_packet = attribute("ptime")
            .and_then(|p| p.trim().parse::<f64>().ok())
            .map(|ms| crate::round_f64(ms * sample_rate as f64 / 1000.0) as u32)
            .filter(|&frames| frames > 0 && frames <= sample_rate)
            .unwrap_or(required.max(1));

        let connection = media.connection.or(self.connection)?;
        // Every `ts-refclk` line of the media section, or, when it has none,
        // of the session (RFC 7273 4.8: the media level overrides the
        // session's). Of those, the clock a receiver can best act on
        // (AES67-2023 8.2): a named grandmaster and its domain, then
        // traceable time, then the sender's own clock, then the first line
        // in a form this crate does not read.
        let lines = |attributes: &[Attribute]| {
            attributes
                .iter()
                .filter(|a| a.name == "ts-refclk")
                .filter_map(|a| a.value.as_deref())
                .map(RefClock::parse)
                .collect::<Vec<_>>()
        };
        let mut clocks = lines(&media.attributes);
        if clocks.is_empty() {
            clocks = lines(&self.attributes);
        }
        let rank = |clock: &RefClock| match clock {
            RefClock::Ptp { .. } => 0,
            RefClock::PtpTraceable => 1,
            RefClock::Local => 2,
            _ => 3,
        };
        let ref_clock = clocks
            .into_iter()
            .enumerate()
            .min_by_key(|(i, clock)| (rank(clock), *i))
            .map_or(RefClock::Unknown, |(_, clock)| clock);
        let media_clock_offset = attribute("mediaclk").and_then(|value| {
            let digits = value.trim().strip_prefix("direct=")?;
            let end = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            digits[..end].parse::<u32>().ok()
        });
        // source-filter: incl IN IP4 <dest> <source>
        let source = attribute("source-filter")
            .and_then(|v| v.split_whitespace().last())
            .and_then(|s| s.parse().ok());

        Some(Ok(StreamInfo {
            name: self.name.clone(),
            origin: self.origin.address.parse().unwrap_or(Ipv4Addr::UNSPECIFIED),
            session_id: self.origin.session_id,
            session_version: self.origin.session_version,
            destination: connection.address,
            port: media.port,
            ttl: connection.ttl.unwrap_or(1),
            payload_type,
            encoding,
            sample_rate,
            channels,
            frames_per_packet,
            ref_clock,
            media_clock_offset,
            source,
        }))
    }
}

/// The reference clock a stream's timestamps are taken from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefClock {
    /// A specific PTP grandmaster in a specific domain.
    Ptp {
        /// The grandmaster's clock identity.
        grandmaster: ClockIdentity,
        /// The PTP domain.
        domain: u8,
    },
    /// Any PTP clock traceable to a primary reference (such as GPS).
    PtpTraceable,
    /// The sender's own free-running clock.
    Local,
    /// Something else, kept as written.
    Other(String),
    /// The description did not say.
    Unknown,
}

impl RefClock {
    fn parse(value: &str) -> RefClock {
        let value = value.trim();
        if value == "local" {
            return RefClock::Local;
        }
        if let Some(ptp) = value.strip_prefix("ptp=") {
            // The 2017 edition of SMPTE ST 2110-10 wrote traceable time
            // without the version (`ptp=traceable`); the 2022 edition
            // corrects it and lets receivers tolerate it (8.2, note 2).
            if ptp == "traceable" {
                return RefClock::PtpTraceable;
            }
            // <version>:<grandmaster>[:<domain>]  or  <version>:traceable
            let mut parts = ptp.split(':');
            let _version = parts.next();
            match parts.next() {
                Some("traceable") => return RefClock::PtpTraceable,
                Some(id) => {
                    if let Some(grandmaster) = ClockIdentity::parse(id) {
                        let domain = parts.next().and_then(|d| d.parse().ok()).unwrap_or(0);
                        return RefClock::Ptp {
                            grandmaster,
                            domain,
                        };
                    }
                }
                None => {}
            }
        }
        RefClock::Other(value.to_string())
    }
}

impl fmt::Display for RefClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefClock::Ptp {
                grandmaster,
                domain,
            } => {
                write!(f, "ptp=IEEE1588-2008:{grandmaster}:{domain}")
            }
            RefClock::PtpTraceable => write!(f, "ptp=IEEE1588-2008:traceable"),
            RefClock::Local => write!(f, "local"),
            RefClock::Other(text) => write!(f, "{}", shown(text)),
            RefClock::Unknown => Ok(()),
        }
    }
}

/// What a receiver needs to know about one audio stream.
#[derive(Debug, Clone, PartialEq, Eq)]
// Not `#[non_exhaustive]`: a sender builds one by literal (see
// `anyway_stream::send_session`), and a field added later is a breaking change
// that a new version number then says.
pub struct StreamInfo {
    /// The session's name.
    pub name: String,
    /// The announcing device's address.
    pub origin: Ipv4Addr,
    /// The session id of the description's origin.
    pub session_id: u64,
    /// The session version of the description's origin.
    pub session_version: u64,
    /// Where the audio is sent: a multicast group, or a unicast address.
    pub destination: Ipv4Addr,
    /// The destination port.
    pub port: u16,
    /// The multicast time to live (1 when the description gives none).
    pub ttl: u8,
    /// The RTP payload type.
    pub payload_type: u8,
    /// The sample encoding.
    pub encoding: Encoding,
    /// The sample rate, in hertz.
    pub sample_rate: u32,
    /// The channel count.
    pub channels: u16,
    /// Audio frames in each packet: 48 for 1 ms at 48 kHz.
    pub frames_per_packet: u32,
    /// The reference clock. Of several `ts-refclk` lines, the one a
    /// receiver can best act on: a named grandmaster, then traceable time,
    /// then `local`, then the first other.
    pub ref_clock: RefClock,
    /// RTP timestamp at the reference clock's epoch (`mediaclk:direct=`).
    pub media_clock_offset: Option<u32>,
    /// The sender's address when the description restricts the source.
    /// It is the last word of the first `source-filter` line that reads as
    /// an address, and does not tell an include filter from an exclude
    /// filter, nor give more than one source: [`Sdp::include_sources`] is
    /// the reader to use to join a group for its sources.
    pub source: Option<Ipv4Addr>,
}

impl StreamInfo {
    /// Packet time in microseconds.
    pub fn packet_time_us(&self) -> u64 {
        self.frames_per_packet as u64 * 1_000_000 / self.sample_rate as u64
    }

    /// Writes the packet time in milliseconds as `a=ptime:` gives it: "1",
    /// or "0.25", with no trailing zeros. For AM824, a packet time in SMPTE
    /// ST 2110-31 Table 1 is written as that table writes it ("1.09" for
    /// 48 frames at 44.1 kHz, "0.12" for 6 frames at 48 kHz), which reads
    /// back to the same frames.
    fn write_ptime(&self, out: &mut dyn fmt::Write) -> fmt::Result {
        if self.encoding == Encoding::Am824 {
            let table_1 = match (self.sample_rate, self.frames_per_packet) {
                (48_000, 48) | (96_000, 96) => Some("1"),
                (48_000, 6) | (96_000, 12) => Some("0.12"),
                (48_000, 4) | (96_000, 8) => Some("0.08"),
                (44_100, 48) => Some("1.09"),
                (44_100, 6) => Some("0.14"),
                (44_100, 4) => Some("0.09"),
                _ => None,
            };
            if let Some(text) = table_1 {
                return out.write_str(text);
            }
        }
        let us = self.packet_time_us();
        if us.is_multiple_of(1000) {
            return write!(out, "{}", us / 1000);
        }
        // Three decimals at most, the last zeros dropped: `us` is whole,
        // so the digits are exact.
        let (whole, mut micros, mut digits) = (us / 1000, us % 1000, 3);
        while micros % 10 == 0 {
            micros /= 10;
            digits -= 1;
        }
        write!(out, "{whole}.{micros:0digits$}")
    }

    #[cfg(test)]
    fn ptime(&self) -> String {
        let mut text = String::new();
        self.write_ptime(&mut text).unwrap();
        text
    }

    /// Records that the stream's PTP clock now comes from `grandmaster`.
    /// Returns whether that changed the description; if so it is a new
    /// version of the same session and must be announced again. A stream
    /// that does not name a grandmaster is left alone.
    pub fn follow_grandmaster(&mut self, grandmaster: ClockIdentity) -> bool {
        match &mut self.ref_clock {
            RefClock::Ptp {
                grandmaster: named, ..
            } if *named != grandmaster => {
                *named = grandmaster;
                self.session_version += 1;
                true
            }
            _ => false,
        }
    }

    /// The `o=` line, which identifies the session and its version.
    pub fn origin_line(&self) -> String {
        format!(
            "o=- {} {} IN IP4 {}\r\n",
            self.session_id, self.session_version, self.origin
        )
    }

    /// Writes the description in the form AES67 devices expect.
    pub fn to_sdp(&self) -> String {
        let mut sdp = String::new();
        // Writing to a `String` does not fail.
        let _ = self.write_sdp(&mut sdp);
        sdp
    }

    /// Writes the same description as [`StreamInfo::to_sdp`] to `out`,
    /// piece by piece: into a fixed buffer, it needs no allocation. Stops
    /// with an error, leaving a part written, if `out` does.
    pub fn write_sdp(&self, out: &mut dyn fmt::Write) -> fmt::Result {
        self.write_sdp_profile(out, "RTP/AVP", None, false)
    }

    /// [`StreamInfo::write_sdp`] with an `a=fmtp` line for the stream's
    /// payload type carrying `parameters` ([`FormatParameters`]: the ST
    /// 2110 `channel-order`, `TSMODE` and `TSDELAY`), written after the
    /// `a=rtpmap` line. With no parameters it writes what
    /// [`StreamInfo::write_sdp`] writes, byte for byte. No allocation.
    pub fn write_sdp_with(
        &self,
        out: &mut dyn fmt::Write,
        parameters: &FormatParameters,
    ) -> fmt::Result {
        self.write_sdp_profile(out, "RTP/AVP", Some(parameters), false)
    }

    /// [`StreamInfo::write_sdp_with`] for a stream whose time is also
    /// traceable (SMPTE ST 2110-10 clause 8.2): when its clock names a PTP
    /// grandmaster ([`RefClock::Ptp`]), a second `a=ts-refclk` line,
    /// `ptp=IEEE1588-2008:traceable`, follows the one naming it. RFC 7273
    /// allows several reference clocks; with both, a receiver that reads
    /// the grandmaster and its domain (AES67-2018 clause 8.2) finds them
    /// first, and one that looks for traceable time (ST 2110-10, AES67-2023
    /// clause 8.2) finds that. [`Sdp::streams`] reads every line and takes
    /// the named one, on whichever line it is. Any other clock is written as by
    /// [`StreamInfo::write_sdp_with`]. No allocation.
    pub fn write_sdp_traceable(
        &self,
        out: &mut dyn fmt::Write,
        parameters: &FormatParameters,
    ) -> fmt::Result {
        self.write_sdp_profile(out, "RTP/AVP", Some(parameters), true)
    }

    /// The stream's `a=ts-refclk` lines: its clock, and after a named PTP
    /// grandmaster traceable time when `traceable`.
    fn write_ref_clock(&self, out: &mut dyn fmt::Write, traceable: bool) -> fmt::Result {
        if self.ref_clock != RefClock::Unknown {
            write!(out, "a=ts-refclk:{}\r\n", self.ref_clock)?;
        }
        if traceable && matches!(self.ref_clock, RefClock::Ptp { .. }) {
            write!(out, "a=ts-refclk:{}\r\n", RefClock::PtpTraceable)?;
        }
        Ok(())
    }

    /// The `a=fmtp` line of `parameters`, if there is anything to write.
    fn write_fmtp(
        &self,
        out: &mut dyn fmt::Write,
        parameters: Option<&FormatParameters>,
    ) -> fmt::Result {
        match parameters {
            Some(parameters) if !parameters.is_empty() => {
                write!(out, "a=fmtp:{} {parameters}\r\n", self.payload_type)
            }
            _ => Ok(()),
        }
    }

    /// [`StreamInfo::write_sdp`] with the media line's transport profile
    /// given, and any format parameters.
    fn write_sdp_profile(
        &self,
        out: &mut dyn fmt::Write,
        profile: &str,
        parameters: Option<&FormatParameters>,
        traceable: bool,
    ) -> fmt::Result {
        write!(out, "v=0\r\n")?;
        write!(
            out,
            "o=- {} {} IN IP4 {}\r\n",
            self.session_id, self.session_version, self.origin
        )?;
        write!(out, "s={}\r\n", self.name)?;
        write!(out, "c=IN IP4 {}/{}\r\n", self.destination, self.ttl)?;
        write!(out, "t=0 0\r\n")?;
        write!(
            out,
            "m=audio {} {profile} {}\r\n",
            self.port, self.payload_type
        )?;
        // The connection again at media level, where it governs (RFC 8866
        // clause 5.7) and where ST 2110-10 clause 8 shows it next to the
        // source filter; the session-level line above stays for receivers
        // that read only that one. Not in a protected stream's description:
        // its authentication tag covers the one connection that applies to
        // the section, so a second line would go uncovered.
        if profile != SECURE_PROFILE {
            write!(out, "c=IN IP4 {}/{}\r\n", self.destination, self.ttl)?;
        }
        write!(
            out,
            "a=rtpmap:{} {}/{}/{}\r\n",
            self.payload_type,
            self.encoding.name(),
            self.sample_rate,
            self.channels
        )?;
        self.write_fmtp(out, parameters)?;
        write!(out, "a=recvonly\r\n")?;
        write!(out, "a=ptime:")?;
        self.write_ptime(out)?;
        write!(out, "\r\n")?;
        self.write_ref_clock(out, traceable)?;
        if let Some(offset) = self.media_clock_offset {
            write!(out, "a=mediaclk:direct={offset}\r\n")?;
        }
        if let Some(source) = self.source {
            write!(
                out,
                "a=source-filter: incl IN IP4 {} {}\r\n",
                self.destination, source
            )?;
        }
        Ok(())
    }
}

/// The stream in one line for a terminal or a log: its name (shown escaped,
/// see [`crate::text`]; `name` itself is kept as it came), where it is sent,
/// its format and packet time, and its clock.
impl fmt::Display for StreamInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let us = self.packet_time_us();
        write!(
            f,
            "\"{}\"  {}:{}  {}/{}/{}  {}.{:03} ms",
            shown(&self.name),
            self.destination,
            self.port,
            self.encoding.name(),
            self.sample_rate,
            self.channels,
            us / 1000,
            us % 1000,
        )?;
        match &self.ref_clock {
            RefClock::Ptp {
                grandmaster,
                domain,
            } => {
                write!(f, "  PTP {grandmaster} domain {domain}")
            }
            RefClock::PtpTraceable => write!(f, "  PTP traceable"),
            RefClock::Local => write!(f, "  local clock"),
            RefClock::Other(text) => write!(f, "  clock {}", shown(text)),
            RefClock::Unknown => write!(f, "  clock not stated"),
        }
    }
}

// Duplicated streams (ST 2110-10 clause 8.5; RFC 7104; RFC 5888).
//
// Everything here is added to the module: nothing above it is changed,
// and `Sdp::parse` does not look at a group at all, so what it takes and
// refuses is what it was.

/// The longest group identification (`a=mid` value, or the group's
/// semantics token) taken, in bytes. A group with a longer one is left out
/// of [`Sdp::groups`] and refused by [`Sdp::duplicates`]
/// ([`DupError::GroupTooLarge`]); the description is still read.
pub const MAX_MID_LEN: usize = 64;

/// A session-level `a=group` line (RFC 5888 clause 5): a semantics token
/// and the `a=mid` values it names, in the order written.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Group {
    /// The semantics token as written (`DUP`, `LS`, ...).
    pub semantics: String,
    /// The identification tags, in order; at most [`MAX_MEDIA`], each at
    /// most [`MAX_MID_LEN`] bytes.
    pub mids: Vec<String>,
}

/// The streams of one `a=group:DUP` (ST 2110-10 clause 8.5; RFC 7104
/// clause 3.1): copies of one stream sent over different paths. The first
/// is the primary.
///
/// What it holds is always writable and reads back equal: two to
/// [`MAX_MEDIA`] legs, unique mids that can be written, one session (name,
/// origin, id and version), legs that agree on payload type, encoding,
/// rate, channels, packet time and media clock offset, and no two legs
/// alike in both destination and source address. It is built by
/// [`Sdp::duplicates`] or by [`Duplicates::new`], which run the same
/// checks, and its parts are read through accessors so that they stay so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicates {
    mids: Vec<String>,
    streams: Vec<StreamInfo>,
}

/// A property the legs of a duplicated stream must share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DupField {
    /// The session: its name, origin address, id and version (the
    /// description is one session; its `o=` line is written once).
    Session,
    /// The RTP payload type.
    PayloadType,
    /// The sample encoding.
    Encoding,
    /// The sample rate.
    SampleRate,
    /// The channel count.
    Channels,
    /// The packet time.
    PacketTime,
    /// The `mediaclk` offset (the same timestamps need the same offset).
    MediaClock,
}

impl fmt::Display for DupField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DupField::Session => "session",
            DupField::PayloadType => "payload type",
            DupField::Encoding => "encoding",
            DupField::SampleRate => "sample rate",
            DupField::Channels => "channel count",
            DupField::PacketTime => "packet time",
            DupField::MediaClock => "media clock offset",
        })
    }
}

/// Why an `a=group:DUP` does not give a [`Duplicates`]
/// ([`Sdp::duplicates`], [`Duplicates::new`]). Names that came from the
/// description are shown escaped.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DupError {
    /// The group names fewer than two legs.
    TooFewLegs {
        /// How many it names.
        legs: usize,
    },
    /// The group has more than [`MAX_MEDIA`] mids, or a token longer than
    /// [`MAX_MID_LEN`].
    GroupTooLarge,
    /// More DUP groups, or more legs in all of them, than
    /// [`Sdp::duplicates`] reads: [`MAX_MEDIA`] of each. It is the last
    /// result, and the groups after it were not read.
    TooMany,
    /// A section has no `a=mid`. RFC 5888 clause 6 allows no grouping then,
    /// whether the section is in the group or not.
    SectionWithoutMid,
    /// No media section has this mid (a mid at session level names none).
    /// RFC 5888 clause 6 has such a group ignored: a caller that does so
    /// reads the description as if the group were absent.
    MissingMid(String),
    /// This mid is on more than one media section, or is listed twice in
    /// the group.
    DuplicateMid(String),
    /// This mid is empty, or over [`MAX_MID_LEN`] bytes, or has whitespace
    /// or a control character, so that it could not be written and read
    /// back ([`Duplicates::new`] only).
    BadMid(String),
    /// [`Duplicates::new`] was given a different number of mids and
    /// streams.
    LegCountDiffers,
    /// The section with this mid is not audio this crate handles.
    NotDecodable(String),
    /// The section with this mid is audio over a limit
    /// ([`Sdp::left_out`] says which).
    OverLimit(String),
    /// A leg differs from the first in a property the legs must share.
    Mismatch {
        /// The leg's mid.
        mid: String,
        /// What differs.
        field: DupField,
    },
    /// Two legs have the same destination address, whatever their ports,
    /// and either has no source filter or both name one source: ST 2110-10
    /// clause 8.5 bars duplicates alike in both destination and source
    /// address, and a port does not tell them apart (RFC 7104 clause 4.1
    /// separates a shared group by source).
    SameDestinationAndSource {
        /// The first leg's mid.
        first: String,
        /// The second leg's mid.
        second: String,
    },
}

impl fmt::Display for DupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DupError::TooFewLegs { legs } => {
                write!(f, "DUP group names {legs} leg(s), needs at least 2")
            }
            DupError::GroupTooLarge => write!(
                f,
                "DUP group has more than {MAX_MEDIA} mids or one over {MAX_MID_LEN} bytes"
            ),
            DupError::TooMany => write!(
                f,
                "more than {MAX_MEDIA} DUP groups or {MAX_MEDIA} legs in all: the rest are not read"
            ),
            DupError::SectionWithoutMid => {
                write!(f, "a media section has no mid, so nothing is grouped")
            }
            DupError::MissingMid(mid) => {
                write!(
                    f,
                    "DUP group names mid \"{}\", no section has it",
                    shown(mid)
                )
            }
            DupError::DuplicateMid(mid) => {
                write!(
                    f,
                    "mid \"{}\" is named twice or on two sections",
                    shown(mid)
                )
            }
            DupError::BadMid(mid) => {
                write!(f, "mid \"{}\" cannot be written and read back", shown(mid))
            }
            DupError::LegCountDiffers => write!(f, "different numbers of mids and streams"),
            DupError::NotDecodable(mid) => {
                write!(
                    f,
                    "section \"{}\" is not audio this crate handles",
                    shown(mid)
                )
            }
            DupError::OverLimit(mid) => {
                write!(f, "section \"{}\" is over a stream limit", shown(mid))
            }
            DupError::Mismatch { mid, field } => {
                write!(f, "leg \"{}\" differs in {field}", shown(mid))
            }
            DupError::SameDestinationAndSource { first, second } => write!(
                f,
                "legs \"{}\" and \"{}\" have the same destination and source address",
                shown(first),
                shown(second)
            ),
        }
    }
}

impl core::error::Error for DupError {}

impl Media {
    /// The section's `a=mid` (RFC 5888 clause 4): the value of its first
    /// `mid` attribute, trimmed; `None` if it has none or it is empty. A
    /// `mid` before the first `m=` line is session-level and belongs to no
    /// section.
    pub fn mid(&self) -> Option<&str> {
        let mid = find(&self.attributes, "mid")?.value.as_deref()?.trim();
        (!mid.is_empty()).then_some(mid)
    }
}

/// Reads the value of an `a=group`: `None` if it has no semantics token,
/// `Some(Err(()))` if over the bounds (nothing is copied before that is
/// known), else the group.
fn read_group(value: &str) -> Option<Result<Group, ()>> {
    let mut tokens = value.split_whitespace();
    let semantics = tokens.next()?;
    if semantics.len() > MAX_MID_LEN {
        return Some(Err(()));
    }
    let mut mids = Vec::new();
    for mid in tokens {
        if mids.len() >= MAX_MEDIA || mid.len() > MAX_MID_LEN {
            return Some(Err(()));
        }
        mids.push(mid.to_string());
    }
    Some(Ok(Group {
        semantics: semantics.to_string(),
        mids,
    }))
}

impl Sdp {
    /// The session-level `a=group` lines (RFC 5888 clause 5), in order. A
    /// line with no semantics token is skipped, and so is one over the
    /// bounds ([`MAX_MEDIA`] mids, each and the semantics at most
    /// [`MAX_MID_LEN`] bytes); [`Sdp::duplicates`] says so for a DUP one.
    /// The mids are not checked against the sections.
    pub fn groups(&self) -> Vec<Group> {
        self.attributes
            .iter()
            .filter(|a| a.name == "group")
            .filter_map(|a| read_group(a.value.as_deref()?)?.ok())
            .collect()
    }

    /// One result for each session-level `a=group:DUP` (RFC 7104 clause
    /// 3.1), in order: the group's legs in the group's order, the first
    /// being the primary, or why it is not usable. The semantics token is
    /// matched without regard to ASCII case (RFC 5888 clause 5 writes its
    /// semantics as ABNF quoted strings, which RFC 5234 clause 2.3 makes
    /// case-insensitive). Other groups are not looked at; a description
    /// with no DUP group gives an empty vector. A mid may be in more than
    /// one group (RFC 5888 clause 6). Never panics.
    ///
    /// A group is refused for: fewer than two legs; being over the bounds
    /// of [`Sdp::groups`]; a section with no mid (RFC 5888 clause 6: no
    /// grouping then); a mid that no section has or that is not unique; a
    /// leg that is not audio taken by [`Sdp::streams`]; a leg that differs
    /// from the first in payload type, encoding, rate, channels, packet
    /// time or `mediaclk` offset (RFC 7104 does not ask this, and its
    /// examples differ in payload type; the legs of an ST 2022-7 stream
    /// carry the same RTP packets, so this crate asks it); and two legs
    /// alike in both destination and source address, whatever their ports
    /// ([`DupError::SameDestinationAndSource`]).
    /// The `ts-refclk` of the legs may differ (two grandmasters).
    ///
    /// What is built is bounded: at most [`MAX_MEDIA`] groups and
    /// [`MAX_MEDIA`] legs in all are read, and the result then ends with
    /// [`DupError::TooMany`]; each section is read once, however many
    /// groups name it.
    pub fn duplicates(&self) -> Vec<Result<Duplicates, DupError>> {
        let mut results = Vec::new();
        let mut built: Option<Vec<Option<Result<StreamInfo, LeftOut>>>> = None;
        let mut legs_left = MAX_MEDIA;
        let values = self
            .attributes
            .iter()
            .filter(|a| a.name == "group")
            .filter_map(|a| a.value.as_deref())
            .filter(|v| {
                v.split_whitespace()
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case("DUP"))
            });
        for value in values {
            if results.len() >= MAX_MEDIA {
                results.push(Err(DupError::TooMany));
                break;
            }
            let Some(group) = read_group(value) else {
                continue;
            };
            let streams =
                built.get_or_insert_with(|| self.media.iter().map(|m| self.stream(m)).collect());
            let result = match group {
                Err(()) => Err(DupError::GroupTooLarge),
                Ok(group) => self.duplicate(group, streams),
            };
            if let Ok(d) = &result {
                if d.streams.len() > legs_left {
                    results.push(Err(DupError::TooMany));
                    break;
                }
                legs_left -= d.streams.len();
            }
            results.push(result);
        }
        results
    }

    fn duplicate(
        &self,
        group: Group,
        built: &[Option<Result<StreamInfo, LeftOut>>],
    ) -> Result<Duplicates, DupError> {
        let legs = group.mids.len();
        if legs < 2 {
            return Err(DupError::TooFewLegs { legs });
        }
        if self.media.iter().any(|m| m.mid().is_none()) {
            return Err(DupError::SectionWithoutMid);
        }
        let mut streams: Vec<StreamInfo> = Vec::with_capacity(legs);
        for (at, mid) in group.mids.iter().enumerate() {
            if group.mids[..at].contains(mid) {
                return Err(DupError::DuplicateMid(mid.clone()));
            }
            let mut sections = (0..self.media.len()).filter(|&i| self.media[i].mid() == Some(mid));
            let section = sections
                .next()
                .ok_or_else(|| DupError::MissingMid(mid.clone()))?;
            if sections.next().is_some() {
                return Err(DupError::DuplicateMid(mid.clone()));
            }
            match &built[section] {
                Some(Ok(stream)) => streams.push(stream.clone()),
                // An encoding this crate does not read is not decodable, as
                // it was before `Limit::Encoding` said it.
                Some(Err(LeftOut {
                    limit: Limit::Encoding,
                    ..
                }))
                | None => return Err(DupError::NotDecodable(mid.clone())),
                Some(Err(_)) => return Err(DupError::OverLimit(mid.clone())),
            }
        }
        Duplicates::new(group.mids, streams)
    }
}

/// Whether `a` and `b` are alike in both destination address and source
/// address, which ST 2110-10 clause 8.5 bars for duplicates: one
/// destination address (whatever the ports), and no source filter on
/// either that tells them apart.
fn could_hear_each_other(a: &StreamInfo, b: &StreamInfo) -> bool {
    a.destination == b.destination
        && match (a.source, b.source) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
}

impl Duplicates {
    /// Makes the legs of a duplicated stream from their mids and streams,
    /// in order (the first is the primary), after the checks
    /// [`Sdp::duplicates`] makes of a description, and these: as many mids
    /// as streams, each mid writable ([`DupError::BadMid`]), and one
    /// session (name, origin, id and version) over all legs, since the
    /// description is written with one `o=` line. The `ts-refclk` of the
    /// legs may differ.
    pub fn new(mids: Vec<String>, streams: Vec<StreamInfo>) -> Result<Duplicates, DupError> {
        if mids.len() != streams.len() {
            return Err(DupError::LegCountDiffers);
        }
        if mids.len() < 2 {
            return Err(DupError::TooFewLegs { legs: mids.len() });
        }
        if mids.len() > MAX_MEDIA {
            return Err(DupError::GroupTooLarge);
        }
        for (at, mid) in mids.iter().enumerate() {
            if mid.is_empty()
                || mid.len() > MAX_MID_LEN
                || mid.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(DupError::BadMid(mid.clone()));
            }
            if mids[..at].contains(mid) {
                return Err(DupError::DuplicateMid(mid.clone()));
            }
        }
        let first = &streams[0];
        for (at, leg) in streams.iter().enumerate().skip(1) {
            let field = if (&leg.name, leg.origin, leg.session_id, leg.session_version)
                != (
                    &first.name,
                    first.origin,
                    first.session_id,
                    first.session_version,
                ) {
                Some(DupField::Session)
            } else if leg.payload_type != first.payload_type {
                Some(DupField::PayloadType)
            } else if leg.encoding != first.encoding {
                Some(DupField::Encoding)
            } else if leg.sample_rate != first.sample_rate {
                Some(DupField::SampleRate)
            } else if leg.channels != first.channels {
                Some(DupField::Channels)
            } else if leg.frames_per_packet != first.frames_per_packet {
                Some(DupField::PacketTime)
            } else if leg.media_clock_offset != first.media_clock_offset {
                Some(DupField::MediaClock)
            } else {
                None
            };
            if let Some(field) = field {
                return Err(DupError::Mismatch {
                    mid: mids[at].clone(),
                    field,
                });
            }
            if let Some(earlier) = streams[..at]
                .iter()
                .position(|other| could_hear_each_other(other, leg))
            {
                return Err(DupError::SameDestinationAndSource {
                    first: mids[earlier].clone(),
                    second: mids[at].clone(),
                });
            }
        }
        Ok(Duplicates { mids, streams })
    }

    /// The legs' mids, in the group's order.
    pub fn mids(&self) -> &[String] {
        &self.mids
    }

    /// The legs' streams, in the same order as [`Duplicates::mids`].
    pub fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    /// The mids and streams, as [`Duplicates::new`] takes them.
    pub fn into_parts(self) -> (Vec<String>, Vec<StreamInfo>) {
        (self.mids, self.streams)
    }

    /// Records that the clock of every leg that names a PTP grandmaster
    /// now comes from `grandmaster`. Returns whether that changed the
    /// description; if so every leg's session version is raised to one more
    /// than the highest held (the description is one session, and its `o=`
    /// line is written from the first leg), and it must be announced
    /// again.
    pub fn follow_grandmaster(&mut self, grandmaster: ClockIdentity) -> bool {
        let mut changed = false;
        for stream in &mut self.streams {
            if let RefClock::Ptp {
                grandmaster: named, ..
            } = &mut stream.ref_clock
            {
                if *named != grandmaster {
                    *named = grandmaster;
                    changed = true;
                }
            }
        }
        if changed {
            let version = self
                .streams
                .iter()
                .map(|s| s.session_version)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            for stream in &mut self.streams {
                stream.session_version = version;
            }
        }
        changed
    }

    /// Writes the description: [`Duplicates::write_sdp`] into a `String`.
    pub fn to_sdp(&self) -> String {
        let mut sdp = String::new();
        // Writing to a `String` does not fail.
        let _ = self.write_sdp(&mut sdp);
        sdp
    }

    /// Writes the description to `out`, piece by piece (into a fixed
    /// buffer it allocates nothing): at session level `v=`, `o=` and `s=`
    /// from the first leg, `t=0 0` and `a=group:DUP` with the mids (RFC
    /// 7104 clause 3.1); then for each leg its `m=`, its own `c=`,
    /// `rtpmap`, `recvonly`, `ptime`, `ts-refclk`, `mediaclk`,
    /// `source-filter` and `a=mid` (RFC 5888 clause 4). What it writes is
    /// what [`Sdp::duplicates`] gives back as an equal value: a
    /// [`Duplicates`] holds only what that accepts. It stops with an error,
    /// leaving a part written, if `out` does.
    pub fn write_sdp(&self, out: &mut dyn fmt::Write) -> fmt::Result {
        self.write_legs(out, None, false)
    }

    /// [`Duplicates::write_sdp`] with an `a=fmtp` line carrying
    /// `parameters` in each leg's section, after its `a=rtpmap` (as
    /// [`StreamInfo::write_sdp_with`]). With no parameters it writes what
    /// [`Duplicates::write_sdp`] writes. No allocation.
    pub fn write_sdp_with(
        &self,
        out: &mut dyn fmt::Write,
        parameters: &FormatParameters,
    ) -> fmt::Result {
        self.write_legs(out, Some(parameters), false)
    }

    /// [`Duplicates::write_sdp_with`] with each leg's clock written as
    /// [`StreamInfo::write_sdp_traceable`] writes it: a leg naming a PTP
    /// grandmaster says traceable time too, on a second `a=ts-refclk`
    /// line. No allocation.
    pub fn write_sdp_traceable(
        &self,
        out: &mut dyn fmt::Write,
        parameters: &FormatParameters,
    ) -> fmt::Result {
        self.write_legs(out, Some(parameters), true)
    }

    fn write_legs(
        &self,
        out: &mut dyn fmt::Write,
        parameters: Option<&FormatParameters>,
        traceable: bool,
    ) -> fmt::Result {
        let first = &self.streams[0];
        write!(out, "v=0\r\n")?;
        write!(
            out,
            "o=- {} {} IN IP4 {}\r\n",
            first.session_id, first.session_version, first.origin
        )?;
        write!(out, "s={}\r\n", first.name)?;
        write!(out, "t=0 0\r\n")?;
        write!(out, "a=group:DUP")?;
        for mid in &self.mids {
            write!(out, " {mid}")?;
        }
        write!(out, "\r\n")?;
        for (mid, s) in self.mids.iter().zip(&self.streams) {
            write!(out, "m=audio {} RTP/AVP {}\r\n", s.port, s.payload_type)?;
            write!(out, "c=IN IP4 {}/{}\r\n", s.destination, s.ttl)?;
            write!(
                out,
                "a=rtpmap:{} {}/{}/{}\r\n",
                s.payload_type,
                s.encoding.name(),
                s.sample_rate,
                s.channels
            )?;
            s.write_fmtp(out, parameters)?;
            write!(out, "a=recvonly\r\n")?;
            write!(out, "a=ptime:")?;
            s.write_ptime(out)?;
            write!(out, "\r\n")?;
            s.write_ref_clock(out, traceable)?;
            if let Some(offset) = s.media_clock_offset {
                write!(out, "a=mediaclk:direct={offset}\r\n")?;
            }
            if let Some(source) = s.source {
                write!(
                    out,
                    "a=source-filter: incl IN IP4 {} {}\r\n",
                    s.destination, source
                )?;
            }
            write!(out, "a=mid:{mid}\r\n")?;
        }
        Ok(())
    }
}

// Protected streams: SRTP (RFC 3711) with its keys carried in the
// description by `a=key-mgmt` (RFC 4567).
//
// Everything here is added to the module: what `Sdp::parse`,
// `Sdp::streams` and `Sdp::left_out` give is what it was, and a protected
// stream is still left out of `streams`. These read such a stream for a
// receiver that holds a key, and write one for a sender.

/// The transport profile of SRTP over RTP/AVP (RFC 3711 section 12; RFC
/// 8866 section 5.14), as the secure writer puts it on the media line.
pub const SECURE_PROFILE: &str = "RTP/SAVP";

/// The attribute that carries a protected stream's description
/// authentication: a Anyway Stream extension (RFC 8866 section 5.13 leaves an
/// attribute it does not know to be ignored by a reader), its value in
/// base64.
pub const SDP_AUTH_ATTRIBUTE: &str = "x-anyway-sdp-auth";

impl Sdp {
    /// The audio streams left out of [`Sdp::streams`] only for being
    /// protected ([`Limit::Protected`]) whose transport profile is one this
    /// version reads (now `RTP/AVP` and [`SECURE_PROFILE`]; a later version
    /// may read more): read as [`Sdp::streams`] reads a plain one, within
    /// the same limits. Whether such a stream can be
    /// played is for a receiver that holds its key to decide, from
    /// [`Sdp::protocol_of`] and [`Sdp::key_mgmt`].
    pub fn protected_streams(&self) -> Vec<StreamInfo> {
        self.media
            .iter()
            .filter(|m| {
                matches!(
                    self.stream(m),
                    Some(Err(LeftOut {
                        limit: Limit::Protected,
                        ..
                    }))
                )
            })
            .filter_map(|m| self.stream_seeing(m, true)?.ok())
            .collect()
    }

    /// The media section `stream` was read from: the first one that reads
    /// as a stream equal to it, from [`Sdp::streams`] or
    /// [`Sdp::protected_streams`]. `None` for a stream this description
    /// does not offer.
    pub fn media_of(&self, stream: &StreamInfo) -> Option<&Media> {
        self.media
            .iter()
            .find(|m| matches!(self.stream_seeing(m, true), Some(Ok(s)) if s == *stream))
    }

    /// The transport profile of the media section `stream` was read from
    /// ([`Media::protocol`], as written: `RTP/AVP`, `RTP/SAVP`).
    pub fn protocol_of(&self, stream: &StreamInfo) -> Option<&str> {
        self.media_of(stream).map(|m| m.protocol.as_str())
    }

    /// The `a=key-mgmt` lines (RFC 4567 section 3.1) that apply to
    /// `stream`, as (protocol identifier, data) pairs in the order written:
    /// those of its media section first, then those of the session. A line
    /// that is not exactly two words (a protocol identifier and its data,
    /// which has no spaces) is skipped whole, never cut. The data is
    /// a slice of the description, not decoded; its length is the
    /// caller's to bound.
    pub fn key_mgmt(&self, stream: &StreamInfo) -> Vec<(&str, &str)> {
        let Some(media) = self.media_of(stream) else {
            return Vec::new();
        };
        media
            .attributes
            .iter()
            .chain(&self.attributes)
            .filter(|a| a.name == "key-mgmt")
            .filter_map(|a| {
                let mut words = a.value.as_deref()?.split_whitespace();
                let (id, data) = (words.next()?, words.next()?);
                // A third word: not a key-mgmt line; skipped whole.
                words.next().is_none().then_some((id, data))
            })
            .collect()
    }

    /// The value of the attribute `name` that applies to `stream`: the
    /// first in its media section, else the first at session level. `None`
    /// when neither has it, or the line has no value.
    pub fn attribute_of(&self, stream: &StreamInfo, name: &str) -> Option<&str> {
        let media = self.media_of(stream)?;
        find(&media.attributes, name)
            .or_else(|| find(&self.attributes, name))
            .and_then(|a| a.value.as_deref())
    }

    /// The format parameters of `stream` ([`FormatParameters`]): read from
    /// the first `a=fmtp` line of its media section whose format is the
    /// stream's payload type. None given (the default) when there is no
    /// such line, or the description does not offer the stream: a
    /// receiver then takes every channel as Undefined (SMPTE ST 2110-30
    /// clause 6.2.2) and the timestamps as `NEW` (ST 2110-10 clause 8.7).
    pub fn format_parameters(&self, stream: &StreamInfo) -> FormatParameters {
        let Some(media) = self.media_of(stream) else {
            return FormatParameters::default();
        };
        media
            .attributes
            .iter()
            .filter(|a| a.name == "fmtp")
            .filter_map(|a| a.value.as_deref())
            .find_map(|value| {
                let (format, parameters) = value.trim_start().split_once(char::is_whitespace)?;
                (format.parse::<u8>().ok()? == stream.payload_type).then_some(parameters)
            })
            .map_or_else(FormatParameters::default, FormatParameters::parse)
    }
}

/// Whether `text` is one or more characters of the base64 alphabet (RFC
/// 4648 section 4), so that it cannot end a line or start another.
fn is_base64(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

impl StreamInfo {
    /// Writes the description of [`StreamInfo::write_sdp`] for a protected
    /// stream: the media line names [`SECURE_PROFILE`], and two lines
    /// follow the others, `a=key-mgmt:mikey <mikey>` (RFC 4567 section
    /// 3.1; a MIKEY message, RFC 3830, in base64) and
    /// `a=x-anyway-sdp-auth:<sdp_auth>` ([`SDP_AUTH_ATTRIBUTE`]).
    /// [`StreamInfo::write_sdp`] is unchanged.
    ///
    /// It writes MIKEY only, the one key management protocol RFC 4567
    /// defines for SDP, and always the authentication line: it is the
    /// writer of a Anyway Stream protected stream, not of key management in
    /// general.
    ///
    /// Both values must be base64 (letters, digits, `+`, `/`, `=`), at
    /// least one character: anything else, which could end the line, is
    /// refused with an error before anything is written.
    pub fn write_sdp_secure(
        &self,
        out: &mut dyn fmt::Write,
        mikey: &str,
        sdp_auth: &str,
    ) -> fmt::Result {
        if !is_base64(mikey) || !is_base64(sdp_auth) {
            return Err(fmt::Error);
        }
        self.write_sdp_profile(out, SECURE_PROFILE, None, false)?;
        write!(out, "a=key-mgmt:mikey {mikey}\r\n")?;
        write!(out, "a={SDP_AUTH_ATTRIBUTE}:{sdp_auth}\r\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_grandmaster_makes_a_new_version_of_the_session() {
        let mut stream = Sdp::parse(DANTE).unwrap().streams().remove(0);
        let first = ClockIdentity::parse("00-1D-C1-FF-FE-12-34-56").unwrap();
        let second = ClockIdentity::parse("00-0B-72-FF-FE-00-00-09").unwrap();
        let before = stream.to_sdp();

        assert!(!stream.follow_grandmaster(first), "the one already named");
        assert_eq!(stream.to_sdp(), before);

        assert!(stream.follow_grandmaster(second));
        let after = Sdp::parse(&stream.to_sdp()).unwrap().streams().remove(0);
        assert_eq!(
            after.ref_clock,
            RefClock::Ptp {
                grandmaster: second,
                domain: 0
            }
        );
        assert_eq!(after.session_id, 1311738121);
        assert_eq!(after.session_version, 1311738122);

        // A stream that names no grandmaster has nothing to change.
        stream.ref_clock = RefClock::PtpTraceable;
        assert!(!stream.follow_grandmaster(first));
        assert_eq!(stream.session_version, 1311738122);
    }

    // In the form a Dante device in AES67 mode announces.
    const DANTE: &str = "v=0\r\n\
        o=- 1311738121 1311738121 IN IP4 192.0.2.50\r\n\
        s=Stagebox : 2\r\n\
        c=IN IP4 239.69.83.67/32\r\n\
        t=0 0\r\n\
        a=keywds:Dante\r\n\
        m=audio 5004 RTP/AVP 97\r\n\
        i=2 channels: Left, Right\r\n\
        a=recvonly\r\n\
        a=rtpmap:97 L24/48000/2\r\n\
        a=ptime:1\r\n\
        a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0\r\n\
        a=mediaclk:direct=142410716\r\n";

    // In the form a RAVENNA device announces: clock at session level,
    // sub-millisecond packets, source filter.
    const RAVENNA: &str = "v=0\n\
        o=- 5 7 IN IP4 198.51.100.9\n\
        s=Console out\n\
        t=0 0\n\
        a=clock-domain:PTPv2 0\n\
        a=ts-refclk:ptp=IEEE1588-2008:traceable\n\
        a=mediaclk:direct=0 rate=48000/1\n\
        m=audio 5004/1 RTP/AVP 98\n\
        c=IN IP4 239.1.2.3/15\n\
        a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9\n\
        a=rtpmap:98 L24/48000/8\n\
        a=framecount:6\n\
        a=ptime:0.125\n\
        a=sync-time:0\n\
        m=video 6000 RTP/AVP 100\n\
        a=rtpmap:100 raw/90000\n";

    #[test]
    fn reads_a_dante_announcement() {
        let sdp = Sdp::parse(DANTE).unwrap();
        assert_eq!(
            sdp.media[0].info.as_deref(),
            Some("2 channels: Left, Right")
        );
        let streams = sdp.streams();
        assert_eq!(streams.len(), 1);
        let s = &streams[0];
        assert_eq!(s.name, "Stagebox : 2");
        assert_eq!(s.origin, Ipv4Addr::new(192, 0, 2, 50));
        assert_eq!(s.destination, Ipv4Addr::new(239, 69, 83, 67));
        assert_eq!((s.port, s.ttl, s.payload_type), (5004, 32, 97));
        assert_eq!(
            (s.encoding, s.sample_rate, s.channels),
            (Encoding::L24, 48_000, 2)
        );
        assert_eq!(s.frames_per_packet, 48);
        assert_eq!(
            s.ref_clock,
            RefClock::Ptp {
                grandmaster: ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]),
                domain: 0
            }
        );
        assert_eq!(s.media_clock_offset, Some(142_410_716));
        assert_eq!(s.source, None);
    }

    #[test]
    fn include_sources_are_given_only_for_an_include_filter_of_addresses() {
        let group = Ipv4Addr::new(239, 1, 2, 3);
        let with = |filters: &str| {
            let text = format!(
                "v=0\no=- 5 7 IN IP4 198.51.100.9\ns=S\nt=0 0\n\
                 m=audio 5004 RTP/AVP 98\nc=IN IP4 239.1.2.3/15\n{filters}\
                 a=rtpmap:98 L24/48000/2\n"
            );
            Sdp::parse(&text).unwrap().include_sources(group)
        };
        let a = Ipv4Addr::new(198, 51, 100, 9);
        let b = Ipv4Addr::new(198, 51, 100, 10);
        assert_eq!(with(""), None);
        assert_eq!(
            with("a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9\n"),
            Some(vec![a])
        );
        // Several sources, and several lines, are one list without repeats.
        assert_eq!(
            with(
                "a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9 198.51.100.10\n\
                 a=source-filter: incl IN IP4 * 198.51.100.10\n"
            ),
            Some(vec![a, b])
        );
        // Not an include filter, or not addresses: no source-specific join.
        assert_eq!(
            with("a=source-filter: excl IN IP4 239.1.2.3 198.51.100.9\n"),
            None
        );
        assert_eq!(
            with(
                "a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9\n\
                 a=source-filter: excl IN IP4 239.1.2.3 198.51.100.10\n"
            ),
            None
        );
        assert_eq!(
            with("a=source-filter: incl IN IP4 239.1.2.3 sender.example.com\n"),
            None
        );
        assert_eq!(with("a=source-filter: incl IN IP4 239.1.2.3\n"), None);
        // A media-level filter completely overrides a session-level one
        // (RFC 4570 section 3.1), whichever mode either is.
        let overriding = |session: &str, media: &str| {
            let text = format!(
                "v=0\no=- 5 7 IN IP4 198.51.100.9\ns=S\nt=0 0\n{session}\
                 m=audio 5004 RTP/AVP 98\nc=IN IP4 239.1.2.3/15\n{media}\
                 a=rtpmap:98 L24/48000/2\n"
            );
            Sdp::parse(&text).unwrap().include_sources(group)
        };
        assert_eq!(
            overriding(
                "a=source-filter: excl IN IP4 239.1.2.3 198.51.100.9\n",
                "a=source-filter: incl IN IP4 239.1.2.3 198.51.100.10\n"
            ),
            Some(vec![b])
        );
        assert_eq!(
            overriding(
                "a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9\n",
                "a=source-filter: excl IN IP4 239.1.2.3 198.51.100.10\n"
            ),
            None
        );
        assert_eq!(
            overriding("a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9\n", ""),
            Some(vec![a])
        );
        // A filter for another group, or for IPv6, does not apply.
        assert_eq!(
            with("a=source-filter: incl IN IP4 239.9.9.9 198.51.100.9\n"),
            None
        );
        assert_eq!(
            with("a=source-filter: incl IN IP6 239.1.2.3 2001:db8::1\n"),
            None
        );
    }

    #[test]
    fn reads_a_ravenna_announcement() {
        let streams = Sdp::parse(RAVENNA).unwrap().streams();
        assert_eq!(streams.len(), 1, "the video section is skipped");
        let s = &streams[0];
        assert_eq!(s.destination, Ipv4Addr::new(239, 1, 2, 3));
        assert_eq!((s.ttl, s.payload_type, s.channels), (15, 98, 8));
        assert_eq!(s.frames_per_packet, 6);
        assert_eq!(s.packet_time_us(), 125);
        assert_eq!(s.ref_clock, RefClock::PtpTraceable);
        assert_eq!(s.media_clock_offset, Some(0));
        assert_eq!(s.source, Some(Ipv4Addr::new(198, 51, 100, 9)));
    }

    #[test]
    fn generated_sdp_reads_back_the_same() {
        for text in [DANTE, RAVENNA] {
            let original = Sdp::parse(text).unwrap().streams().remove(0);
            let again = Sdp::parse(&original.to_sdp()).unwrap().streams().remove(0);
            assert_eq!(original, again);
        }
    }

    /// The written description gives the connection in the media section
    /// too, with the source filter there (RFC 8866 clause 5.7 allows `c=`
    /// at either level or both; the media-level one governs), as ST
    /// 2110-10 clause 8 shows and as a reader that looks only in the media
    /// section (the AMWA IS-05 test tool) needs. The session-level `c=` is
    /// kept, for receivers that read only that one. The assertions print
    /// no description: the secure one carries key-management text.
    #[test]
    fn connection_and_source_filter_are_written_in_the_media_section() {
        let stream = Sdp::parse(RAVENNA).unwrap().streams().remove(0);
        let text = stream.to_sdp();
        let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
        let m = lines.iter().position(|l| l.starts_with("m=")).unwrap();
        let (session, media) = lines.split_at(m);
        let connection = "c=IN IP4 239.1.2.3/15";
        assert_eq!(session.iter().filter(|l| l.starts_with("c=")).count(), 1);
        assert!(session.contains(&connection));
        assert_eq!(media.iter().filter(|l| l.starts_with("c=")).count(), 1);
        // RFC 8866 clause 5 order: m=, then i=, c=, b=, k=, then a=.
        assert_eq!(media[1], connection);
        assert!(media.contains(&"a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9"));
        assert!(!session.iter().any(|l| l.starts_with("a=source-filter")));
        // Read back, the stream is the same one.
        assert_eq!(Sdp::parse(&text).unwrap().streams().remove(0), stream);
        // The secure form keeps one `c=`, at session level: its
        // authentication tag covers the connection that applies to the
        // section, and a second line would be left uncovered.
        let mut secure = String::new();
        stream
            .write_sdp_secure(&mut secure, "QUJD", "QUJD")
            .unwrap();
        assert_eq!(secure.matches("\r\nc=").count(), 1);
        let lines: Vec<&str> = secure.split("\r\n").collect();
        let m = lines.iter().position(|l| l.starts_with("m=")).unwrap();
        assert!(lines[..m].contains(&connection));
    }

    #[test]
    fn packet_times_are_written_exactly() {
        let mut s = Sdp::parse(DANTE).unwrap().streams().remove(0);
        for (frames, text) in [
            (48, "1"),
            (6, "0.125"),
            (12, "0.25"),
            (16, "0.333"),
            (192, "4"),
        ] {
            s.frames_per_packet = frames;
            assert_eq!(s.ptime(), text);
            let back = Sdp::parse(&s.to_sdp()).unwrap().streams().remove(0);
            assert_eq!(back.frames_per_packet, frames);
        }
    }

    #[test]
    fn streams_over_a_limit_are_left_out_and_said() {
        let text = "v=0\no=- 7 1 IN IP4 192.0.2.1\ns=Big\u{1b}[2J\nc=IN IP4 239.69.0.1\n\
                    m=audio 5004 RTP/AVP 96\na=rtpmap:96 L24/384000/8\n\
                    m=audio 5006 RTP/AVP 96\na=rtpmap:96 L24/768000/2\n\
                    m=audio 5008 RTP/AVP 96\na=rtpmap:96 L24/48000/1024\n\
                    m=audio 5010 RTP/AVP 96\na=rtpmap:96 L24/48000/0\n";
        let sdp = Sdp::parse(text).unwrap();
        let streams = sdp.streams();
        assert_eq!(streams.len(), 1);
        assert_eq!((streams[0].sample_rate, streams[0].channels), (384_000, 8));
        let left_out = sdp.left_out();
        assert_eq!(left_out.len(), 2, "{left_out:?}");
        assert_eq!(
            (
                left_out[0].sample_rate,
                left_out[0].channels,
                left_out[0].limit
            ),
            (768_000, 2, Limit::SampleRate)
        );
        assert_eq!(
            (
                left_out[1].sample_rate,
                left_out[1].channels,
                left_out[1].limit
            ),
            (48_000, 1024, Limit::RingBytes)
        );
        assert_eq!(left_out[0].name, "Big\u{1b}[2J");
        assert_eq!(left_out[0].session_id, 7);
        assert_eq!(left_out[0].port, 5006);
        let said = left_out[1].to_string();
        assert_eq!(
            said,
            "\"Big\\u{1b}[2J\" (port 5008) left out: over the limit: 48000 Hz \
             and 1024 channels need a 256.0 MiB receive buffer, over 64 MiB"
        );
        assert!(left_out[0]
            .to_string()
            .ends_with("over the limit: 768000 Hz, over 384000 Hz"));
        assert_eq!(ring_bytes(48_000, 2), 65_536 * 8);
    }

    #[test]
    fn unknown_encodings_are_left_out_with_their_name() {
        let long = "X".repeat(60);
        let text = format!(
            "v=0\no=- 7 1 IN IP4 192.0.2.1\ns=Odd\u{1b}[2J\nc=IN IP4 239.69.0.1\n\
             m=audio 5004 RTP/AVP 96\na=rtpmap:96 L32/48000/2\n\
             m=audio 5006 RTP/AVP 96\na=rtpmap:96 x.other-F32/96000/4\n\
             m=audio 5008 RTP/SAVP 96\na=rtpmap:96 L32/48000/2\n\
             m=audio 5010 RTP/AVP 96\na=rtpmap:96 {long}/48000\n\
             m=audio 5012 RTP/AVP 96\na=rtpmap:96 L32/fast/2\n\
             m=audio 5014 RTP/AVP 96\na=rtpmap:96 L32/48000/0\n\
             m=audio 5016 RTP/AVP 96\na=rtpmap:96 AM824\u{1b}/48000/2\n\
             m=video 5018 RTP/AVP 96\na=rtpmap:96 raw/90000\n\
             m=audio 5020 RTP/AVP 97\na=rtpmap:97 L24/48000/2\n"
        );
        let sdp = Sdp::parse(&text).unwrap();
        assert_eq!(sdp.streams().len(), 1);
        assert_eq!(sdp.streams()[0].port, 5020);
        let left_out = sdp.left_out();
        let said: Vec<(u16, u32, u16, Limit, &str)> = left_out
            .iter()
            .map(|l| {
                (
                    l.port,
                    l.sample_rate,
                    l.channels,
                    l.limit,
                    l.encoding.as_str(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                (5004, 48_000, 2, Limit::Encoding, "L32"),
                (5006, 96_000, 4, Limit::Encoding, "x.other-F32"),
                // Protected and of an unknown encoding: the encoding is said.
                (5008, 48_000, 2, Limit::Encoding, "L32"),
                (5010, 48_000, 1, Limit::Encoding, &long[..MAX_ENCODING_LEN]),
                (5016, 48_000, 2, Limit::Encoding, "AM824\u{1b}"),
            ]
        );
        assert_eq!(
            left_out[0].to_string(),
            "\"Odd\\u{1b}[2J\" (port 5004) left out: encoding \"L32\" is one this build cannot read"
        );
        assert!(left_out[4]
            .to_string()
            .ends_with("left out: encoding \"AM824\\u{1b}\" is one this build cannot read"));
        assert_eq!(left_out[2].profile, "RTP/SAVP");
        // Not offered to a key holder, and read from no section.
        assert!(sdp.protected_streams().is_empty());
    }

    #[test]
    fn a_left_out_known_encoding_keeps_its_name_as_written() {
        let text = "v=0\no=- 7 1 IN IP4 192.0.2.1\ns=Big\nc=IN IP4 239.69.0.1\n\
                    m=audio 5004 RTP/AVP 96\na=rtpmap:96 l24/768000/2\n\
                    m=audio 5006 RTP/SAVP 96\na=rtpmap:96 L16/48000/2\n";
        let left_out = Sdp::parse(text).unwrap().left_out();
        let said: Vec<(Limit, &str)> = left_out
            .iter()
            .map(|l| (l.limit, l.encoding.as_str()))
            .collect();
        assert_eq!(
            said,
            [(Limit::SampleRate, "l24"), (Limit::Protected, "L16")]
        );
    }

    #[test]
    fn l16_and_l24_writer_text_is_unchanged() {
        for (encoding, rtpmap) in [
            ("L24", "a=rtpmap:97 L24/48000/2\r\n"),
            ("L16", "a=rtpmap:97 L16/48000/2\r\n"),
        ] {
            let text = format!(
                "v=0\no=- 7 3 IN IP4 192.0.2.1\ns=Mix\nc=IN IP4 239.69.0.1/32\nt=0 0\n\
                 m=audio 5004 RTP/AVP 97\na=rtpmap:97 {encoding}/48000/2\na=ptime:1\n\
                 a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0\n\
                 a=mediaclk:direct=0\n"
            );
            let stream = Sdp::parse(&text).unwrap().streams().remove(0);
            assert_eq!(
                stream.to_sdp(),
                format!(
                    "v=0\r\no=- 7 3 IN IP4 192.0.2.1\r\ns=Mix\r\nc=IN IP4 239.69.0.1/32\r\n\
                     t=0 0\r\nm=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.0.1/32\r\n\
                     {rtpmap}a=recvonly\r\na=ptime:1\r\n\
                     a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0\r\n\
                     a=mediaclk:direct=0\r\n"
                )
            );
        }
    }

    #[test]
    fn l20_and_f32_sections_are_read_in_any_case_and_written_back() {
        let text = "v=0\no=- 7 1 IN IP4 192.0.2.1\ns=New\nc=IN IP4 239.69.0.1/32\nt=0 0\n\
                    m=audio 5004 RTP/AVP 120\na=rtpmap:120 L20/48000/2\na=ptime:1\n\
                    m=audio 5006 RTP/AVP 120\na=rtpmap:120 l20/96000/3\na=ptime:0.125\n\
                    m=audio 5008 RTP/AVP 122\na=rtpmap:122 x.anyway-F32/48000/7\na=ptime:1\n\
                    m=audio 5010 RTP/AVP 122\na=rtpmap:122 X.Paradiso-f32/192000/1\n";
        let sdp = Sdp::parse(text).unwrap();
        assert!(sdp.left_out().is_empty(), "{:?}", sdp.left_out());
        let streams = sdp.streams();
        let read: Vec<(u16, u8, Encoding, u32, u16, u32)> = streams
            .iter()
            .map(|s| {
                (
                    s.port,
                    s.payload_type,
                    s.encoding,
                    s.sample_rate,
                    s.channels,
                    s.frames_per_packet,
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                (5004, 120, Encoding::L20, 48_000, 2, 48),
                (5006, 120, Encoding::L20, 96_000, 3, 12),
                (5008, 122, Encoding::F32, 48_000, 7, 48),
                (5010, 122, Encoding::F32, 192_000, 1, 192),
            ]
        );
        for stream in &streams {
            let written = stream.to_sdp();
            let name = stream.encoding.name();
            assert!(
                written.contains(&format!(
                    "a=rtpmap:{} {name}/{}/{}\r\n",
                    stream.payload_type, stream.sample_rate, stream.channels
                )),
                "{written}"
            );
            let back = Sdp::parse(&written).unwrap().streams();
            assert_eq!(back.len(), 1, "{written}");
            assert_eq!(back[0].encoding, stream.encoding);
            assert_eq!(back[0].channels, stream.channels);
        }
        assert!(streams[2].to_sdp().contains(" x.anyway-F32/48000/7\r\n"));
    }

    /// AM824 sections are read in any case, and written with the packet
    /// times of SMPTE ST 2110-31 Table 1 ("1.09", "0.12", ...), which read
    /// back to the same frames; another packet time is written as for any
    /// other encoding.
    #[test]
    fn am824_sections_are_read_and_written_with_table_1_packet_times() {
        let text = "v=0\no=- 7 1 IN IP4 192.0.2.1\ns=AES3\nc=IN IP4 239.69.0.1/32\nt=0 0\n\
                    m=audio 5004 RTP/AVP 121\na=rtpmap:121 AM824/48000/6\na=ptime:1\n\
                    m=audio 5006 RTP/AVP 121\na=rtpmap:121 am824/44100/2\na=ptime:1.09\n\
                    m=audio 5008 RTP/AVP 121\na=rtpmap:121 Am824/96000/30\na=ptime:0.12\n\
                    m=audio 5010 RTP/AVP 121\na=rtpmap:121 AM824/44100/60\na=ptime:0.14\n\
                    m=audio 5012 RTP/AVP 121\na=rtpmap:121 AM824/48000/90\na=ptime:0.08\n";
        let sdp = Sdp::parse(text).unwrap();
        assert!(sdp.left_out().is_empty(), "{:?}", sdp.left_out());
        let read: Vec<(Encoding, u32, u16, u32)> = sdp
            .streams()
            .iter()
            .map(|s| (s.encoding, s.sample_rate, s.channels, s.frames_per_packet))
            .collect();
        assert_eq!(
            read,
            [
                (Encoding::Am824, 48_000, 6, 48),
                (Encoding::Am824, 44_100, 2, 48),
                (Encoding::Am824, 96_000, 30, 12),
                (Encoding::Am824, 44_100, 60, 6),
                (Encoding::Am824, 48_000, 90, 4),
            ]
        );

        let mut s = sdp.streams().remove(0);
        for (rate, frames, ptime) in [
            (48_000, 48, "1"),
            (48_000, 6, "0.12"),
            (48_000, 4, "0.08"),
            (96_000, 96, "1"),
            (96_000, 12, "0.12"),
            (96_000, 8, "0.08"),
            (44_100, 48, "1.09"),
            (44_100, 6, "0.14"),
            (44_100, 4, "0.09"),
            // Outside Table 1: written as for any encoding.
            (48_000, 12, "0.25"),
            (192_000, 192, "1"),
            (44_100, 441, "10"),
        ] {
            s.sample_rate = rate;
            s.frames_per_packet = frames;
            assert_eq!(s.ptime(), ptime, "{rate} Hz, {frames} frames");
            let written = s.to_sdp();
            assert!(
                written.contains(&format!("a=rtpmap:121 AM824/{rate}/6\r\n")),
                "{written}"
            );
            assert!(
                written.contains(&format!("a=ptime:{ptime}\r\n")),
                "{written}"
            );
            let back = Sdp::parse(&written).unwrap().streams().remove(0);
            assert_eq!(back.encoding, Encoding::Am824);
            assert_eq!(back.frames_per_packet, frames, "{rate} Hz, {ptime}");
        }

        // The same packet times for L24 keep their exact text.
        s.encoding = Encoding::L24;
        for (rate, frames, ptime) in [(48_000, 6, "0.125"), (44_100, 48, "1.088")] {
            s.sample_rate = rate;
            s.frames_per_packet = frames;
            assert_eq!(s.ptime(), ptime);
        }
    }

    fn description(media_line: &str, extra: &str) -> String {
        format!(
            "v=0\r\no=- 9 1 IN IP4 192.0.2.1\r\ns=Secret\r\nc=IN IP4 239.69.0.1/32\r\nt=0 0\r\n\
             {media_line}\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n{extra}"
        )
    }

    #[test]
    fn a_protected_stream_is_left_out_and_said_not_offered() {
        for profile in ["RTP/SAVP", "RTP/SAVPF", "rtp/savp", "UDP/TLS/RTP/SAVP"] {
            let text = description(&format!("m=audio 5004 {profile} 97"), "");
            let sdp = Sdp::parse(&text).unwrap();
            assert!(sdp.streams().is_empty(), "{profile}");
            let left_out = sdp.left_out();
            assert_eq!(left_out.len(), 1, "{profile}");
            assert_eq!(left_out[0].limit, Limit::Protected);
            assert_eq!(
                left_out[0].to_string(),
                "\"Secret\" (port 5004) left out: protected (SRTP): this build cannot read it"
            );
        }
    }

    #[test]
    fn a_profile_that_is_not_srtp_is_said_by_name_not_called_encrypted() {
        let text = description("m=audio 5004 RTP/AVPF 97", "");
        let sdp = Sdp::parse(&text).unwrap();
        assert!(sdp.streams().is_empty());
        let left_out = sdp.left_out();
        assert_eq!(left_out[0].limit, Limit::Profile);
        assert_eq!(left_out[0].profile, "RTP/AVPF");
        assert_eq!(
            left_out[0].to_string(),
            "\"Secret\" (port 5004) left out: transport profile \"RTP/AVPF\" is one this build cannot read"
        );
        // Long and hostile tokens are bounded and escaped.
        let text = description(
            &format!("m=audio 5004 {}\u{1b}[2J 97", "X".repeat(5000)),
            "",
        );
        let said = Sdp::parse(&text).unwrap().left_out()[0].to_string();
        assert!(said.len() < 300, "{}", said.len());
        assert!(!said.contains('\u{1b}'), "{said:?}");
        // With crypto lines it is protected all the same.
        let text = description("m=audio 5004 RTP/AVPF 97", "a=crypto:1 x inline:y\r\n");
        assert_eq!(
            Sdp::parse(&text).unwrap().left_out()[0].limit,
            Limit::Protected
        );
    }

    #[test]
    fn debug_output_leaves_out_inline_keys() {
        let key = "d0RmdmcmVCspeEc3QGZiNWpVLFJhQX1cfHAwJSoj";
        let text = description(
            "m=audio 5004 RTP/SAVP 97",
            &format!(
                "a=CRYPTO:1 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^20|1:4;INLINE:{key} KDR=1\r\n\
                 a=fmtp:97 inline:shown\r\n"
            ),
        );
        let sdp = Sdp::parse(&text).unwrap();
        for shown in [format!("{sdp:?}"), format!("{sdp:#?}")] {
            assert!(!shown.contains(key), "{shown}");
            assert!(
                shown.contains(
                    "1 AES_CM_128_HMAC_SHA1_80 inline:<redacted>|2^20|1:4;INLINE:<redacted> KDR=1"
                ),
                "{shown}"
            );
            // Only a=crypto values are changed, and the value itself is kept.
            assert!(shown.contains("inline:shown"), "{shown}");
        }
        let redacted = text_without_inline_keys(&text);
        assert!(!redacted.contains(key), "{redacted}");
        assert!(
            redacted.contains("a=fmtp:97 inline:shown\r\n"),
            "{redacted}"
        );
        assert_eq!(
            redacted.len(),
            text.len() - 2 * key.len() + 2 * "<redacted>".len()
        );
        let crypto = sdp.media[0]
            .attributes
            .iter()
            .find(|a| a.name == "CRYPTO")
            .unwrap();
        assert!(crypto.value.as_deref().unwrap().contains(key));
        assert_eq!(without_inline_keys("1 x inline:"), "1 x inline:<redacted>");
        assert_eq!(without_inline_keys("no keys"), "no keys");
    }

    #[test]
    fn a_stream_with_crypto_or_key_management_is_not_offered() {
        let key = "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:d0RmdmcmVCspeEc3QGZiNWpVLFJhQX1cfHAwJSoj\r\n";
        let mgmt = "a=key-mgmt:mikey AQAFgM0XflABAAAAAAAAAAAAAAsAyONQ6gAAAAAA\r\n";
        for extra in [key, mgmt, "a=CRYPTO:1 x inline:y\r\n"] {
            // On the media section, and at the session level.
            let on_media = description("m=audio 5004 RTP/AVP 97", extra);
            let on_session = on_media.replace("t=0 0\r\n", &format!("t=0 0\r\n{extra}"));
            for text in [on_media, on_session] {
                let sdp = Sdp::parse(&text).unwrap();
                assert!(sdp.streams().is_empty(), "{text}");
                assert_eq!(sdp.left_out().len(), 1, "{text}");
                assert_eq!(sdp.left_out()[0].limit, Limit::Protected);
            }
        }
        // Without them the same description is offered.
        let plain = description("m=audio 5004 RTP/AVP 97", "");
        assert_eq!(Sdp::parse(&plain).unwrap().streams().len(), 1);
    }

    #[test]
    fn a_protected_and_a_plain_stream_of_one_description_are_told_apart() {
        let text = description("m=audio 5004 RTP/SAVP 97", "")
            + "m=audio 5006 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n";
        let sdp = Sdp::parse(&text).unwrap();
        assert_eq!(
            sdp.streams().iter().map(|s| s.port).collect::<Vec<_>>(),
            [5006]
        );
        assert_eq!(
            sdp.left_out().iter().map(|s| s.port).collect::<Vec<_>>(),
            [5004]
        );
    }

    #[test]
    fn odd_profile_tokens_never_panic() {
        let long = "R".repeat(100_000);
        for profile in [
            "RTP/AVP".to_string(),
            "Rtp/Avp".to_string(),
            "RTP/AVP ".to_string(),
            "\u{1b}[2J".to_string(),
            "\u{0}".to_string(),
            "RTP/\u{10ffff}".to_string(),
            long,
        ] {
            let text = description(&format!("m=audio   5004    {profile}   97"), "");
            if let Ok(sdp) = Sdp::parse(&text) {
                let (streams, left_out) = (sdp.streams(), sdp.left_out());
                // Offered, or left out: never both, never neither.
                assert_eq!(streams.len() + left_out.len(), 1);
                for l in &left_out {
                    let _ = l.to_string();
                }
            }
        }
        // The plain profile, in any case, is still offered.
        for profile in ["RTP/AVP", "rtp/avp"] {
            let text = description(&format!("m=audio 5004 {profile} 97"), "");
            assert_eq!(Sdp::parse(&text).unwrap().streams().len(), 1, "{profile}");
        }
    }

    #[test]
    fn names_and_clocks_from_the_network_are_shown_escaped_and_kept_raw() {
        use crate::text::is_hidden;
        let name = "Stage\u{1b}[2J\u{9b}31m\u{1b}]52;c;ZXZpbA==\u{7}\rfake\u{202e}kcab\u{2066}";
        let text = format!(
            "v=0\no=- 1 1 IN IP4 192.0.2.1\ns={name}\nc=IN IP4 239.69.0.1\n\
             m=audio 5004 RTP/AVP 96\na=rtpmap:96 L24/48000/2\n\
             a=ts-refclk:odd\u{1b}[31m\u{202e}\n"
        );
        let s = Sdp::parse(&text).unwrap().streams().remove(0);
        // Kept as it came, for matching.
        assert_eq!(s.name, name);
        let shown = s.to_string();
        assert!(!shown.chars().any(is_hidden), "{shown:?}");
        assert!(
            shown.starts_with(
                "\"Stage\\u{1b}[2J\\u{9b}31m\\u{1b}]52;c;ZXZpbA==\\u{7}\\u{d}fake\\u{202e}kcab\\u{2066}\""
            ),
            "{shown}"
        );
        assert!(shown.ends_with("clock odd\\u{1b}[31m\\u{202e}"), "{shown}");
        let clock = s.ref_clock.to_string();
        assert!(!clock.chars().any(is_hidden), "{clock:?}");
        // An error quoting what it read.
        let bad = "v=0\no=- 1 1 IN IP4 192.0.2.1\ns=x\nc=IN IP4 \u{1b}]52;c;eA==\u{7}\n";
        let error = Sdp::parse(bad).unwrap_err().to_string();
        assert!(!error.chars().any(is_hidden), "{error:?}");
        assert!(error.contains("\\u{1b}]52"), "{error}");
    }

    #[test]
    fn defaults_and_odd_clocks() {
        let text = "v=0\no=- 1 1 IN IP4 192.0.2.1\ns=x\nc=IN IP4 192.0.2.2\n\
                    m=audio 5004 RTP/AVP 96\na=rtpmap:96 L16/44100\n\
                    a=ts-refclk:localmac=00-11-22-33-44-55\n";
        let s = Sdp::parse(text).unwrap().streams().remove(0);
        assert_eq!((s.encoding, s.channels, s.ttl), (Encoding::L16, 1, 1));
        // The required packet (AES67-2023 7.2.1) when ptime is absent: at
        // 44.1 kHz that is 48 frames, not the 44 of a millisecond.
        assert_eq!(s.frames_per_packet, 48);
        for (rate, frames) in [
            (48_000, 48),
            (96_000, 96),
            (88_200, 96),
            (192_000, 192),
            (32_000, 32),
        ] {
            let text = text.replace("L16/44100", &format!("L16/{rate}"));
            let s = Sdp::parse(&text).unwrap().streams().remove(0);
            assert_eq!(s.frames_per_packet, frames, "{rate} Hz");
        }
        assert_eq!(
            s.ref_clock,
            RefClock::Other("localmac=00-11-22-33-44-55".into())
        );
        assert_eq!(s.media_clock_offset, None);
    }

    /// AES67-2023 8.2 (PICS 8.2-1): a stream may name its clock on more
    /// than one `ts-refclk` line (RFC 7273). Every line of the section is
    /// read: a named grandmaster and its domain is taken whichever line it
    /// is on, before traceable time, the sender's own clock, or a form
    /// this crate does not read.
    #[test]
    fn every_ts_refclk_line_is_read_and_a_named_grandmaster_taken_first() {
        let named_line = "a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0\r\n";
        let named = RefClock::Ptp {
            grandmaster: ClockIdentity::parse("00-1D-C1-FF-FE-12-34-56").unwrap(),
            domain: 0,
        };
        let traceable = "a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n";
        let localmac = "a=ts-refclk:localmac=00-11-22-33-44-55\r\n";
        let local = "a=ts-refclk:local\r\n";
        let read = |lines: &[&str]| {
            let text = DANTE.replace(named_line, &lines.concat());
            Sdp::parse(&text).unwrap().streams().remove(0).ref_clock
        };
        // Named and traceable, in either order.
        assert_eq!(read(&[named_line, traceable]), named);
        assert_eq!(read(&[traceable, named_line]), named);
        // Behind a form not read, and behind the sender's own clock.
        assert_eq!(read(&[localmac, named_line]), named);
        assert_eq!(read(&[local, named_line]), named);
        // No named grandmaster: traceable time, then the sender's clock,
        // whichever line it is on; a form not read only when alone.
        assert_eq!(read(&[localmac, traceable]), RefClock::PtpTraceable);
        assert_eq!(read(&[local, traceable]), RefClock::PtpTraceable);
        assert_eq!(read(&[localmac, local]), RefClock::Local);
        assert_eq!(
            read(&[localmac]),
            RefClock::Other("localmac=00-11-22-33-44-55".into())
        );
        assert_eq!(read(&[]), RefClock::Unknown);
    }

    /// RFC 7273 (clause 4.8): a media section's own `ts-refclk` lines are
    /// taken over the session's; the session's apply when it has none.
    #[test]
    fn a_media_sections_own_ts_refclk_lines_are_taken_over_the_sessions() {
        let text = RAVENNA.replace(
            "a=rtpmap:98 L24/48000/8\n",
            "a=rtpmap:98 L24/48000/8\na=ts-refclk:local\n",
        );
        assert_ne!(text, RAVENNA, "the line was added");
        let s = Sdp::parse(&text).unwrap().streams().remove(0);
        assert_eq!(s.ref_clock, RefClock::Local);
        let s = Sdp::parse(RAVENNA).unwrap().streams().remove(0);
        assert_eq!(s.ref_clock, RefClock::PtpTraceable);
    }

    /// SMPTE ST 2110-10 clause 8.2, note 2: the 2017 edition's
    /// `ptp=traceable`, without the version, is read as traceable time.
    #[test]
    fn the_2017_form_of_traceable_time_is_tolerated() {
        let text = DANTE.replace(
            "a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0",
            "a=ts-refclk:ptp=traceable",
        );
        assert_ne!(text, DANTE, "the line was replaced");
        let s = Sdp::parse(&text).unwrap().streams().remove(0);
        assert_eq!(s.ref_clock, RefClock::PtpTraceable);
        // Written back in the 2022 form.
        assert!(s
            .to_sdp()
            .contains("a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n"));
    }

    #[test]
    fn traceable_time_is_written_after_the_named_grandmaster_on_every_leg() {
        let stream = Sdp::parse(DANTE).unwrap().streams().remove(0);
        let named = "a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0\r\n";
        let traceable = "a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n";
        let mut text = String::new();
        stream
            .write_sdp_traceable(&mut text, &FormatParameters::default())
            .unwrap();
        assert!(
            text.contains(&format!("{named}{traceable}")),
            "named, then traceable"
        );
        assert_eq!(text.matches("a=ts-refclk:").count(), 2);
        // Otherwise the text of write_sdp, and read back the same stream:
        // the first line, naming the grandmaster and its domain.
        assert_eq!(text.replace(traceable, ""), stream.to_sdp());
        assert_eq!(Sdp::parse(&text).unwrap().streams().remove(0), stream);

        // A clock that names no grandmaster gets no second line.
        for clock in [RefClock::PtpTraceable, RefClock::Unknown] {
            let mut other = stream.clone();
            other.ref_clock = clock;
            let (mut plain, mut asked) = (String::new(), String::new());
            other.write_sdp(&mut plain).unwrap();
            other
                .write_sdp_traceable(&mut asked, &FormatParameters::default())
                .unwrap();
            assert_eq!(asked, plain, "{:?}", other.ref_clock);
        }

        // Two legs: both lines on each.
        let mut second = stream.clone();
        second.destination = Ipv4Addr::new(239, 69, 1, 2);
        let legs =
            Duplicates::new(vec!["a".into(), "b".into()], vec![stream.clone(), second]).unwrap();
        let mut text = String::new();
        legs.write_sdp_traceable(&mut text, &FormatParameters::default())
            .unwrap();
        assert_eq!(text.matches(&format!("{named}{traceable}")).count(), 2);
        let read = Sdp::parse(&text).unwrap().duplicates().remove(0).unwrap();
        assert_eq!(read, legs);
    }

    /// The `a=fmtp` line of ST 2110-30 clause 6.2.2 and ST 2110-10 clause
    /// 8.7: written after `a=rtpmap` for the stream's payload type, read
    /// back as written, and absent (the text of `write_sdp`, byte for
    /// byte) when there is nothing to say.
    #[test]
    fn format_parameters_are_written_for_the_payload_type_and_read_back() {
        use crate::fmtp::{ChannelOrder, TimestampMode};
        let stream = Sdp::parse(DANTE).unwrap().streams().remove(0);
        let mut none = String::new();
        stream
            .write_sdp_with(&mut none, &FormatParameters::default())
            .unwrap();
        assert_eq!(none, stream.to_sdp());

        let parameters = FormatParameters {
            channel_order: Some(ChannelOrder::parse("ST").unwrap()),
            timestamp_mode: Some(TimestampMode::New),
            timestamp_delay_us: Some(1000),
            ..FormatParameters::default()
        };
        let mut text = String::new();
        stream.write_sdp_with(&mut text, &parameters).unwrap();
        let rtpmap = format!("a=rtpmap:{} L24/48000/2\r\n", stream.payload_type);
        let fmtp = format!(
            "a=fmtp:{} channel-order=SMPTE2110.(ST); TSMODE=NEW; TSDELAY=1000\r\n",
            stream.payload_type
        );
        assert!(
            text.contains(&format!("{rtpmap}{fmtp}")),
            "the fmtp line follows the rtpmap line"
        );
        let sdp = Sdp::parse(&text).unwrap();
        let read = sdp.streams().remove(0);
        assert_eq!(read, stream, "the rest is unchanged");
        assert_eq!(sdp.format_parameters(&read), parameters);

        // A line for another payload type is not the stream's.
        let other = text.replace(&format!("a=fmtp:{} ", stream.payload_type), "a=fmtp:127 ");
        let sdp = Sdp::parse(&other).unwrap();
        let read = sdp.streams().remove(0);
        assert_eq!(sdp.format_parameters(&read), FormatParameters::default());
        // No line: every channel Undefined, timestamps NEW.
        let plain = Sdp::parse(DANTE).unwrap();
        let fp = plain.format_parameters(&plain.streams()[0]);
        assert_eq!(fp.timestamp_mode_or_default(), TimestampMode::New);
        assert_eq!(
            fp.channel_groups(2),
            [crate::fmtp::ChannelGroup::Undefined(2)]
        );
    }

    #[test]
    fn duplicated_legs_each_carry_the_format_parameters() {
        use crate::fmtp::ChannelOrder;
        let first = Sdp::parse(DANTE).unwrap().streams().remove(0);
        let mut second = first.clone();
        second.destination = Ipv4Addr::new(239, 69, 9, 9);
        let legs = Duplicates::new(
            vec!["primary".into(), "secondary".into()],
            vec![first, second],
        )
        .unwrap();
        let mut none = String::new();
        legs.write_sdp_with(&mut none, &FormatParameters::default())
            .unwrap();
        assert_eq!(none, legs.to_sdp());

        let parameters = FormatParameters {
            channel_order: Some(ChannelOrder::parse("DM").unwrap()),
            ..FormatParameters::default()
        };
        let mut text = String::new();
        legs.write_sdp_with(&mut text, &parameters).unwrap();
        assert_eq!(text.matches("a=fmtp:").count(), 2, "one fmtp line a leg");
        let sdp = Sdp::parse(&text).unwrap();
        let read = sdp.duplicates().remove(0).unwrap();
        assert_eq!(read, legs, "the legs read back the same");
        for stream in read.streams() {
            assert_eq!(sdp.format_parameters(stream), parameters);
        }
    }

    #[test]
    fn rejects_malformed_descriptions() {
        assert!(Sdp::parse("o=- 1 1 IN IP4 192.0.2.1\ns=x\n").is_err());
        assert!(Sdp::parse("v=0\ns=x\n").is_err());
        assert!(Sdp::parse("v=0\no=- 1 1 IN IP4 192.0.2.1\nnonsense\n").is_err());
        assert!(Sdp::parse("v=0\no=- 1 1 IN IP4 192.0.2.1\nc=IN IP6 ff02::1\n").is_err());
    }
}
