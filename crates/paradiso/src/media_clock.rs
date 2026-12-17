// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a stream's description says its media clock is (`a=mediaclk`,
//! RFC 7273), and so whether its timestamps can be read against the
//! reference clock (`ts-refclk`) it names.
//!
//! SMPTE ST 2110-10 clause 8.3 allows two forms, and obliges a sender to
//! put one in every stream's description at media level (AES67 clause 8.3
//! likewise); neither standard says what a receiver is to assume when it
//! is missing:
//!
//! * `mediaclk:direct=<offset>`: the media clock is derived from the
//!   reference clock, the offset being the RTP timestamp at its epoch
//!   (ST 2110-10 clause 7.3 asks senders for zero). A receiver that
//!   follows that clock (PTP) can play the stream at the time its
//!   timestamps say.
//! * `mediaclk:sender`: the media clock is the sender's own, not locked to
//!   the reference clock. Its timestamps cannot be turned into PTP time by
//!   any offset, even when `ts-refclk` names a PTP clock: a receiver plays
//!   such a stream from its packets' arrival (see [`crate::stream_clock`]).
//!
//! A description with no `mediaclk` line is read here as `direct` at the
//! offset the stream gives, or 0: this crate's choice, for
//! interoperability with senders that leave the line out, not a rule of
//! either standard. A form not known is played from arrival, as `sender`
//! is (see [`MediaClockKind::follows_reference`]).
//!
//! [`paradiso_proto::sdp::StreamInfo`] keeps only the offset, so it cannot
//! tell `sender` from a description that says nothing:
//! [`MediaClockKind::of`] reads the description itself.

use std::fmt;

use paradiso_proto::sdp::{Sdp, StreamInfo};

/// The most of an unknown `mediaclk` value kept, in characters.
const MAX_OTHER_LEN: usize = 64;

/// What a stream's `a=mediaclk` line says.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaClockKind {
    /// `direct=<offset>`: derived from the reference clock. A bare
    /// `direct` is offset 0.
    Direct {
        /// The RTP timestamp at the PTP epoch.
        offset: u32,
    },
    /// `sender`: the sender's own clock, not derived from the reference
    /// clock.
    Sender,
    /// No `mediaclk` line, at media or session level.
    Unstated,
    /// A form this crate does not know, kept (shortened) to be told.
    Other(String),
}

impl MediaClockKind {
    /// Reads an `a=mediaclk:` value. RFC 7273 lets parameters follow the
    /// source (`direct=0 rate=48000/1`): they are not looked at.
    pub fn parse(value: &str) -> MediaClockKind {
        let value = value.trim();
        let source = value.split_whitespace().next().unwrap_or("");
        if source.eq_ignore_ascii_case("sender") {
            return MediaClockKind::Sender;
        }
        let other = || MediaClockKind::Other(value.chars().take(MAX_OTHER_LEN).collect());
        let (name, offset) = source.split_once('=').unwrap_or((source, ""));
        if !name.eq_ignore_ascii_case("direct") {
            return other();
        }
        if offset.is_empty() {
            return MediaClockKind::Direct { offset: 0 };
        }
        match offset.parse::<u32>() {
            Ok(offset) => MediaClockKind::Direct { offset },
            Err(_) => other(),
        }
    }

    /// What `stream`'s media clock is, from the description `sdp` it was
    /// read from: the `mediaclk` line of its media section, or else of the
    /// session (as [`Sdp::streams`] reads the offset). The media section is
    /// the audio one at the stream's port and address with its payload
    /// type; if none is, what the stream alone says
    /// ([`MediaClockKind::from_stream`]).
    pub fn of(sdp: &Sdp, stream: &StreamInfo) -> MediaClockKind {
        let media = sdp.media.iter().find(|m| {
            m.kind == "audio"
                && m.port == stream.port
                && m.connection.or(sdp.connection).map(|c| c.address) == Some(stream.destination)
                && m.formats.first().and_then(|f| f.parse::<u8>().ok()) == Some(stream.payload_type)
        });
        let Some(media) = media else {
            return MediaClockKind::from_stream(stream);
        };
        let line = media
            .attributes
            .iter()
            .find(|a| a.name == "mediaclk")
            .or_else(|| sdp.attributes.iter().find(|a| a.name == "mediaclk"));
        match line {
            None => MediaClockKind::Unstated,
            Some(line) => MediaClockKind::parse(line.value.as_deref().unwrap_or("")),
        }
    }

    /// What a [`StreamInfo`] alone can say: `direct` with its offset when
    /// it has one, else [`MediaClockKind::Unstated`] (it cannot tell
    /// `sender` from a description with no `mediaclk`).
    pub fn from_stream(stream: &StreamInfo) -> MediaClockKind {
        match stream.media_clock_offset {
            Some(offset) => MediaClockKind::Direct { offset },
            None => MediaClockKind::Unstated,
        }
    }

    /// Whether the stream's timestamps may be read against the reference
    /// clock it names: [`MediaClockKind::Direct`], and a description with
    /// no `mediaclk` line, read as `direct` at the offset the stream gives
    /// (0 when it gives none), as before this was looked at. The standards
    /// (ST 2110-10 clauses 7.3 and 8.3, AES67 clause 8.3) oblige senders to
    /// give the line and set no default for a receiver: reading its absence
    /// as `direct=0` is this crate's choice, for interoperability with
    /// senders that leave it out. Not [`MediaClockKind::Sender`], nor a
    /// form this crate does not know ([`MediaClockKind::Other`]): no offset
    /// can be trusted to turn PTP time into such a stream's timestamps, so
    /// it is played from its packets' arrival.
    pub fn follows_reference(&self) -> bool {
        matches!(
            self,
            MediaClockKind::Direct { .. } | MediaClockKind::Unstated
        )
    }
}

impl fmt::Display for MediaClockKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaClockKind::Direct { offset } => write!(f, "direct={offset}"),
            MediaClockKind::Sender => f.write_str("sender"),
            MediaClockKind::Unstated => f.write_str("not stated"),
            MediaClockKind::Other(text) => write!(f, "{:?}", text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_forms_of_the_line_are_read() {
        let direct = |offset| MediaClockKind::Direct { offset };
        assert_eq!(MediaClockKind::parse("direct=0"), direct(0));
        assert_eq!(
            MediaClockKind::parse(" direct=963214424 "),
            direct(963_214_424)
        );
        assert_eq!(MediaClockKind::parse("direct=0 rate=48000/1"), direct(0));
        assert_eq!(MediaClockKind::parse("direct"), direct(0));
        assert_eq!(MediaClockKind::parse("sender"), MediaClockKind::Sender);
        assert_eq!(MediaClockKind::parse("SENDER"), MediaClockKind::Sender);
        assert_eq!(
            MediaClockKind::parse("direct=abc"),
            MediaClockKind::Other("direct=abc".into())
        );
        assert_eq!(
            MediaClockKind::parse("direct=4294967296"),
            MediaClockKind::Other("direct=4294967296".into())
        );
        assert_eq!(
            MediaClockKind::parse("IEEE2002:x"),
            MediaClockKind::Other("IEEE2002:x".into())
        );
        let long = "x".repeat(500);
        assert_eq!(
            MediaClockKind::parse(&long),
            MediaClockKind::Other("x".repeat(MAX_OTHER_LEN))
        );
        assert!(!MediaClockKind::Sender.follows_reference());
        assert!(direct(5).follows_reference());
        assert!(MediaClockKind::Unstated.follows_reference());
        assert!(!MediaClockKind::Other("IEEE2002:x".into()).follows_reference());
    }

    const HEAD: &str =
        "v=0\r\no=- 7 1 IN IP4 192.0.2.1\r\ns=S\r\nc=IN IP4 239.69.1.2/32\r\nt=0 0\r\n";

    fn first(text: &str) -> (Sdp, StreamInfo) {
        let sdp = Sdp::parse(text).expect("parses");
        let stream = sdp.streams().remove(0);
        (sdp, stream)
    }

    #[test]
    fn the_kind_is_read_from_the_stream_s_media_section_then_the_session() {
        let media = "m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n\
                     a=ts-refclk:ptp=IEEE1588-2008:00-11-22-FF-FE-33-44-55:0\r\n";
        let (sdp, stream) = first(&format!("{HEAD}{media}a=mediaclk:sender\r\n"));
        assert_eq!(stream.media_clock_offset, None);
        assert_eq!(MediaClockKind::of(&sdp, &stream), MediaClockKind::Sender);

        let (sdp, stream) = first(&format!("{HEAD}{media}"));
        assert_eq!(MediaClockKind::of(&sdp, &stream), MediaClockKind::Unstated);

        let (sdp, stream) = first(&format!("{HEAD}{media}a=mediaclk:direct=42\r\n"));
        assert_eq!(
            MediaClockKind::of(&sdp, &stream),
            MediaClockKind::Direct { offset: 42 }
        );

        // At session level (RFC 7273 and AES67 allow it; ST 2110-10 asks
        // for media level, but nothing is gained by refusing it).
        let session = HEAD.replace("t=0 0\r\n", "t=0 0\r\na=mediaclk:sender\r\n");
        let (sdp, stream) = first(&format!("{session}{media}"));
        assert_eq!(MediaClockKind::of(&sdp, &stream), MediaClockKind::Sender);
        // Media level wins.
        let (sdp, stream) = first(&format!("{session}{media}a=mediaclk:direct=0\r\n"));
        assert_eq!(
            MediaClockKind::of(&sdp, &stream),
            MediaClockKind::Direct { offset: 0 }
        );
    }

    #[test]
    fn each_stream_of_a_description_has_its_own_kind() {
        let text = format!(
            "{HEAD}m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n\
             a=mediaclk:direct=0\r\nm=audio 5006 RTP/AVP 98\r\n\
             a=rtpmap:98 L24/48000/2\r\na=mediaclk:sender\r\n"
        );
        let sdp = Sdp::parse(&text).unwrap();
        let streams = sdp.streams();
        assert_eq!(
            MediaClockKind::of(&sdp, &streams[0]),
            MediaClockKind::Direct { offset: 0 }
        );
        assert_eq!(
            MediaClockKind::of(&sdp, &streams[1]),
            MediaClockKind::Sender
        );
        // A stream not in it: what the stream says.
        let mut elsewhere = streams[0].clone();
        elsewhere.port = 6000;
        elsewhere.media_clock_offset = Some(9);
        assert_eq!(
            MediaClockKind::of(&sdp, &elsewhere),
            MediaClockKind::Direct { offset: 9 }
        );
    }
}
