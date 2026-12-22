// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The link's own messages, and telling them from RTP and RTCP on the one
//! UDP port.
//!
//! A datagram's first byte says what it is. RTP and RTCP begin with 128 to
//! 191 (RFC 7983), and the payload type tells the two apart (RFC 5761).
//! The link's own messages begin with 10, in a range RFC 7983 leaves to no
//! protocol, so that DTLS (20 to 63) can join them on the port later.
//! Anything else is dropped.
//!
//! The messages are a closed list. None changes a setting, a name or a
//! patch at the other end. They are not authenticated: see
//! [`crate::session`] for what that means and what stops a stranger.

use alloc::string::String;
use core::fmt;

/// The first four bytes of every message of the link's own.
const MAGIC: [u8; 4] = [10, b'A', b'W', b'L'];
/// The version of these messages. Another is refused.
pub const VERSION: u8 = 1;
const HEADER: usize = 6;

/// The size of every [`Message::Hello`]: as large as the largest answer to
/// one, so an answer is never larger than what asked for it.
pub const HELLO_BYTES: usize = 200;
/// Room enough for any message.
pub const MAX_BYTES: usize = HELLO_BYTES;
/// The longest name an end may give itself, in bytes.
pub const MAX_NAME: usize = 64;

/// What a datagram on the link's port is, by its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Datagram {
    /// Audio.
    Rtp,
    /// A report, or a request for lost packets.
    Rtcp,
    /// One of the link's own messages.
    Link,
    /// Nothing a link carries: to be dropped.
    Other,
}

/// Tells what a datagram is from its first two bytes.
pub fn classify(datagram: &[u8]) -> Datagram {
    match datagram {
        [128..=191, 192..=223, ..] => Datagram::Rtcp,
        [128..=191, ..] => Datagram::Rtp,
        _ if datagram.starts_with(&MAGIC) => Datagram::Link,
        _ => Datagram::Other,
    }
}

/// The linear PCM a link carries (AES67-2023 7.1 names both).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pcm {
    /// 16-bit samples.
    L16,
    /// 24-bit samples.
    L24,
}

impl Pcm {
    /// Bytes in one sample.
    pub fn bytes(self) -> usize {
        match self {
            Pcm::L16 => 2,
            Pcm::L24 => 3,
        }
    }
}

/// The audio one end sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Format {
    /// 16 or 24 bits.
    pub pcm: Pcm,
    /// Channels in each frame.
    pub channels: u16,
    /// Frames a second.
    pub sample_rate: u32,
    /// Frames in each packet.
    pub frames: u16,
    /// The RTP payload type.
    pub payload_type: u8,
    /// The RTP synchronisation source.
    pub ssrc: u32,
}

/// The most audio in one packet: with every header it still fits the 1,280
/// bytes every IPv6 path and Tailscale carry.
pub const MAX_AUDIO_BYTES: usize = 1152;
/// The sample rates a link carries.
pub const SAMPLE_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

impl Format {
    /// This audio; see [`Format::is_valid`] for what a link carries.
    pub fn new(
        pcm: Pcm,
        channels: u16,
        sample_rate: u32,
        frames: u16,
        payload_type: u8,
        ssrc: u32,
    ) -> Format {
        Format {
            pcm,
            channels,
            sample_rate,
            frames,
            payload_type,
            ssrc,
        }
    }

    /// Samples a second, of all channels together: what the memory to
    /// receive it follows from.
    pub fn samples_per_second(&self) -> u64 {
        self.channels as u64 * self.sample_rate as u64
    }

    /// Bytes of audio in each packet.
    pub fn audio_bytes(&self) -> usize {
        self.pcm.bytes() * self.channels as usize * self.frames as usize
    }

    /// The length of one packet, in nanoseconds.
    pub fn packet_ns(&self) -> i64 {
        self.frames as i64 * crate::SECOND / self.sample_rate as i64
    }

    /// What the stream needs of the line in bits a second, with its RTP,
    /// UDP and IPv4 headers (40 bytes).
    pub fn bits_per_second(&self) -> u64 {
        (self.audio_bytes() as u64 + 40) * 8 * self.sample_rate as u64 / self.frames as u64
    }

    /// Whether a link can carry it: 1 channel or more, one of
    /// [`SAMPLE_RATES`], 1 to 20 ms packets of at most [`MAX_AUDIO_BYTES`] of audio, and a
    /// dynamic payload type.
    pub fn is_valid(&self) -> bool {
        SAMPLE_RATES.contains(&self.sample_rate)
            && self.channels > 0
            && self.frames > 0
            && (900_000..=20 * crate::MS).contains(&self.packet_ns())
            && (1..=MAX_AUDIO_BYTES).contains(&self.audio_bytes())
            && (96..=127).contains(&self.payload_type)
    }
}

/// What times an end's audio, as that end says. A claim, never a fact: it is
/// shown, and compared with this end's own clock, and served to nobody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ClockState {
    /// Timed by PTP; otherwise by the machine's own clock.
    pub ptp: bool,
    /// PTP, and its grandmaster says its time is traceable.
    pub traceable: bool,
    /// The PTP domain.
    pub domain: u8,
    /// The grandmaster's identity.
    pub grandmaster: [u8; 8],
    /// Goes up by one at each change of any of these.
    pub changes: u16,
}

/// What an end says of itself when a link is made.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Description {
    /// Its name, for people: at most [`MAX_NAME`] bytes, no control
    /// characters.
    pub name: String,
    /// The audio it sends, if it sends any.
    pub sends: Option<Format>,
    /// What times that audio.
    pub clock: ClockState,
}

impl Description {
    /// An end of this name that sends nothing, timed by its own clock.
    pub fn new(name: &str) -> Description {
        Description {
            name: clean_name(name),
            ..Description::default()
        }
    }
}

/// Cuts a name to what a [`Description`] may carry.
pub fn clean_name(name: &str) -> String {
    let mut clean = String::new();
    for c in name.chars().filter(|c| !c.is_control()) {
        if clean.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        clean.push(c);
    }
    clean
}

/// Why a call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// The other end is in a link with someone else.
    Busy,
    /// The other end does not take the audio offered (more channels or
    /// a higher rate than it allows, or a format it does not know).
    Format,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refusal::Busy => "the other end is already in a link with someone else",
            Refusal::Format => {
                "the other end does not take this audio: it allows fewer channels, a lower rate, \
                 or another format"
            }
        })
    }
}

/// Why an end is not sending the audio it described.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Paused {
    /// It is sending.
    #[default]
    No,
    /// The line does not carry the stream.
    Bandwidth,
    /// It is timed by PTP, and has no PTP time yet.
    NoTime,
}

/// What an end has received so far, for the other end to judge the line by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Report {
    /// Packets of audio that came, copies included, modulo 2^32.
    pub arrived: u32,
    /// Packets lost on the way, modulo 2^32.
    pub lost: u32,
    /// Of those, the ones a copy repaired in time.
    pub repaired: u32,
    /// Breaks in the audio.
    pub dropouts: u32,
    /// The delay it plays at, in milliseconds; 0 before it plays.
    pub delay_ms: u16,
    /// More came to its port in the last second than it reads: what is
    /// missing may be lost there, and not on the line.
    pub crowded: bool,
}

/// Sent by both ends five times a second while a link is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct State {
    /// Counts these messages, so that an old one arriving late is known.
    pub number: u32,
    /// The sender's clock when it was sent, to be given back.
    pub token: u64,
    /// The newest token heard from the other end, and how long ago it came,
    /// in microseconds.
    pub echo: Option<(u64, u32)>,
    /// What times the sender's audio now.
    pub clock: ClockState,
    /// Whether it is sending the audio it described.
    pub paused: Paused,
    /// What it has received.
    pub report: Report,
}

/// One of the link's own messages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
#[non_exhaustive]
pub enum Message {
    /// Caller to listener: a link, please. Sent first with a zero cookie,
    /// then with the one from the [`Message::Challenge`].
    Hello {
        /// The caller's own number for the link, the same in every call it
        /// makes: a link is known by this, not by an address.
        link: u64,
        /// A number the caller made up for this call.
        call: u64,
        /// The listener's cookie, or 0.
        cookie: u64,
        /// The caller.
        from: Description,
    },
    /// Listener to caller: say that again, with this number, to show that
    /// you are where you say.
    Challenge {
        /// The call's number.
        call: u64,
        /// To be given back.
        cookie: u64,
    },
    /// Listener to caller: the link is up.
    Accept {
        /// The call's number.
        call: u64,
        /// The link's number, in every later message.
        session: u64,
        /// The listener.
        from: Description,
    },
    /// Listener to caller: no.
    Refuse {
        /// The call's number.
        call: u64,
        /// Why.
        why: Refusal,
    },
    /// Either way: see [`State`].
    State {
        /// The link's number.
        session: u64,
        /// The state.
        state: State,
    },
    /// Either way: this end is leaving.
    Goodbye {
        /// The link's number.
        session: u64,
    },
    /// Either way, to an address the link was heard from but does not use
    /// yet: are you there? It never says the link's number, as whoever is
    /// there may not know it.
    PathCheck {
        /// A number made up for this check.
        probe: u64,
        /// Shows that this end knows the link's number.
        proof: u64,
    },
    /// The answer to a [`Message::PathCheck`], to where that came from.
    PathAnswer {
        /// As it came.
        probe: u64,
        /// Shows that this end knows the link's number too.
        proof: u64,
    },
}

struct Writer<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) {
        self.out[self.at..self.at + bytes.len()].copy_from_slice(bytes);
        self.at += bytes.len();
    }

    fn description(&mut self, from: &Description) {
        self.clock(&from.clock);
        match &from.sends {
            None => self.put(&[0]),
            Some(format) => {
                self.put(&[match format.pcm {
                    Pcm::L16 => 16,
                    Pcm::L24 => 24,
                }]);
                self.put(&format.channels.to_be_bytes());
                self.put(&format.sample_rate.to_be_bytes());
                self.put(&format.frames.to_be_bytes());
                self.put(&[format.payload_type]);
                self.put(&format.ssrc.to_be_bytes());
            }
        }
        let name = clean_name(&from.name);
        self.put(&[name.len() as u8]);
        self.put(name.as_bytes());
    }

    fn clock(&mut self, clock: &ClockState) {
        self.put(&[clock.ptp as u8 | (clock.traceable as u8) << 1, clock.domain]);
        self.put(&clock.grandmaster);
        self.put(&clock.changes.to_be_bytes());
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|[byte]| byte)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_be_bytes)
    }

    fn clock(&mut self) -> Option<ClockState> {
        let flags = self.u8()?;
        let ptp = flags & 1 != 0;
        Some(ClockState {
            ptp,
            // Traceable means nothing without PTP.
            traceable: ptp && flags & 2 != 0,
            domain: self.u8()?,
            grandmaster: self.take()?,
            changes: self.u16()?,
        })
    }

    fn description(&mut self) -> Option<Description> {
        let clock = self.clock()?;
        let pcm = match self.u8()? {
            0 => None,
            16 => Some(Pcm::L16),
            24 => Some(Pcm::L24),
            _ => return None,
        };
        let sends = match pcm {
            None => None,
            Some(pcm) => Some(Format {
                pcm,
                channels: self.u16()?,
                sample_rate: self.u32()?,
                frames: self.u16()?,
                payload_type: self.u8()?,
                ssrc: self.u32()?,
            }),
        };
        if sends.is_some_and(|format| !format.is_valid()) {
            return None;
        }
        let length = self.u8()? as usize;
        let name = self.0.get(..length).filter(|_| length <= MAX_NAME)?;
        self.0 = &self.0[length..];
        let name = core::str::from_utf8(name).ok()?;
        if name.chars().any(char::is_control) {
            return None;
        }
        Some(Description {
            name: name.into(),
            sends,
            clock,
        })
    }
}

impl Message {
    /// Writes the message into `out` and returns its length.
    ///
    /// # Panics
    ///
    /// If `out` is shorter than [`MAX_BYTES`].
    pub fn write(&self, out: &mut [u8]) -> usize {
        let out = &mut out[..MAX_BYTES];
        out.fill(0);
        let mut w = Writer { out, at: 0 };
        w.put(&MAGIC);
        w.put(&[VERSION]);
        match self {
            Message::Hello {
                link,
                call,
                cookie,
                from,
            } => {
                w.put(&[1]);
                w.put(&link.to_be_bytes());
                w.put(&call.to_be_bytes());
                w.put(&cookie.to_be_bytes());
                w.description(from);
                // Padded: see HELLO_BYTES.
                w.at = HELLO_BYTES;
            }
            Message::Challenge { call, cookie } => {
                w.put(&[2]);
                w.put(&call.to_be_bytes());
                w.put(&cookie.to_be_bytes());
            }
            Message::Accept {
                call,
                session,
                from,
            } => {
                w.put(&[3]);
                w.put(&call.to_be_bytes());
                w.put(&session.to_be_bytes());
                w.description(from);
            }
            Message::Refuse { call, why } => {
                w.put(&[4]);
                w.put(&call.to_be_bytes());
                w.put(&[match why {
                    Refusal::Busy => 1,
                    Refusal::Format => 2,
                }]);
            }
            Message::State { session, state } => {
                w.put(&[5]);
                w.put(&session.to_be_bytes());
                w.put(&state.number.to_be_bytes());
                w.put(&state.token.to_be_bytes());
                let (token, held) = state.echo.unwrap_or((0, 0));
                w.put(&[state.echo.is_some() as u8]);
                w.put(&token.to_be_bytes());
                w.put(&held.to_be_bytes());
                w.clock(&state.clock);
                w.put(&[match state.paused {
                    Paused::No => 0,
                    Paused::Bandwidth => 1,
                    Paused::NoTime => 2,
                }]);
                let report = &state.report;
                for count in [
                    report.arrived,
                    report.lost,
                    report.repaired,
                    report.dropouts,
                ] {
                    w.put(&count.to_be_bytes());
                }
                w.put(&report.delay_ms.to_be_bytes());
                w.put(&[report.crowded as u8]);
            }
            Message::Goodbye { session } => {
                w.put(&[6]);
                w.put(&session.to_be_bytes());
            }
            Message::PathCheck { probe, proof } | Message::PathAnswer { probe, proof } => {
                w.put(&[match self {
                    Message::PathCheck { .. } => 7,
                    _ => 8,
                }]);
                w.put(&probe.to_be_bytes());
                w.put(&proof.to_be_bytes());
            }
        }
        w.at
    }

    /// Reads a message; `None` for anything that is not one, whole and of
    /// this version. Bytes after a message are ignored.
    pub fn read(datagram: &[u8]) -> Option<Message> {
        if datagram.len() < HEADER || datagram[..4] != MAGIC || datagram[4] != VERSION {
            return None;
        }
        let mut r = Reader(&datagram[HEADER..]);
        Some(match datagram[5] {
            // A short hello could draw an answer larger than itself.
            1 if datagram.len() < HELLO_BYTES => return None,
            1 => Message::Hello {
                link: r.u64()?,
                call: r.u64()?,
                cookie: r.u64()?,
                from: r.description()?,
            },
            2 => Message::Challenge {
                call: r.u64()?,
                cookie: r.u64()?,
            },
            3 => Message::Accept {
                call: r.u64()?,
                session: r.u64()?,
                from: r.description()?,
            },
            4 => Message::Refuse {
                call: r.u64()?,
                why: match r.u8()? {
                    1 => Refusal::Busy,
                    2 => Refusal::Format,
                    _ => return None,
                },
            },
            5 => {
                let session = r.u64()?;
                let number = r.u32()?;
                let token = r.u64()?;
                let heard = r.u8()? != 0;
                let echo = (r.u64()?, r.u32()?);
                Message::State {
                    session,
                    state: State {
                        number,
                        token,
                        echo: heard.then_some(echo),
                        clock: r.clock()?,
                        paused: match r.u8()? {
                            0 => Paused::No,
                            1 => Paused::Bandwidth,
                            2 => Paused::NoTime,
                            _ => return None,
                        },
                        report: Report {
                            arrived: r.u32()?,
                            lost: r.u32()?,
                            repaired: r.u32()?,
                            dropouts: r.u32()?,
                            delay_ms: r.u16()?,
                            crowded: r.u8()? != 0,
                        },
                    },
                }
            }
            6 => Message::Goodbye { session: r.u64()? },
            7 => Message::PathCheck {
                probe: r.u64()?,
                proof: r.u64()?,
            },
            8 => Message::PathAnswer {
                probe: r.u64()?,
                proof: r.u64()?,
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    pub(crate) fn stereo() -> Format {
        Format {
            pcm: Pcm::L24,
            channels: 2,
            sample_rate: 48_000,
            frames: 48,
            payload_type: 97,
            ssrc: 0x1234_5678,
        }
    }

    fn all() -> Vec<Message> {
        let clock = ClockState {
            ptp: true,
            traceable: true,
            domain: 3,
            grandmaster: [1, 2, 3, 4, 5, 6, 7, 8],
            changes: 9,
        };
        let from = Description {
            name: "Studio B".into(),
            sends: Some(stereo()),
            clock,
        };
        let state = State {
            number: 7,
            token: 1 << 40,
            echo: Some((99, 1234)),
            clock,
            paused: Paused::Bandwidth,
            report: Report {
                arrived: 1,
                lost: 2,
                repaired: 3,
                dropouts: 4,
                delay_ms: 240,
                crowded: true,
            },
        };
        std::vec![
            Message::Hello {
                link: 5,
                call: 1,
                cookie: 2,
                from: from.clone(),
            },
            Message::Hello {
                link: 5,
                call: 1,
                cookie: 2,
                from: Description::default(),
            },
            Message::Challenge { call: 1, cookie: 2 },
            Message::Accept {
                call: 1,
                session: 3,
                from,
            },
            Message::Refuse {
                call: 1,
                why: Refusal::Busy,
            },
            Message::Refuse {
                call: 1,
                why: Refusal::Format,
            },
            Message::State { session: 3, state },
            Message::State {
                session: 3,
                state: State::default(),
            },
            Message::Goodbye { session: 3 },
            Message::PathCheck { probe: 3, proof: 4 },
            Message::PathAnswer { probe: 3, proof: 4 },
        ]
    }

    #[test]
    fn every_message_is_read_as_written() {
        for message in all() {
            let mut out = [0xaa; MAX_BYTES];
            let length = message.write(&mut out);
            assert_eq!(Message::read(&out[..length]), Some(message));
            assert_eq!(classify(&out[..length]), Datagram::Link);
        }
    }

    #[test]
    fn a_message_cut_anywhere_is_refused_and_never_panics() {
        for message in all() {
            let mut out = [0; MAX_BYTES];
            let length = message.write(&mut out);
            for cut in 0..length {
                assert_eq!(Message::read(&out[..cut]), None, "{message:?} cut to {cut}");
            }
        }
    }

    #[test]
    fn random_bytes_after_the_header_never_panic() {
        let mut seed = 1u64;
        for _ in 0..200_000 {
            let mut bytes = [0u8; MAX_BYTES];
            for byte in &mut bytes {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (seed >> 33) as u8;
            }
            bytes[..4].copy_from_slice(&MAGIC);
            bytes[4] = VERSION;
            bytes[5] %= 10;
            if let Some(Message::Hello { from, .. } | Message::Accept { from, .. }) =
                Message::read(&bytes)
            {
                assert!(from.name.len() <= MAX_NAME);
                assert!(from.sends.is_none_or(|f| f.is_valid()));
            }
        }
    }

    #[test]
    fn no_answer_is_larger_than_a_hello() {
        for message in all() {
            let mut out = [0; MAX_BYTES];
            let length = message.write(&mut out);
            if matches!(message, Message::Hello { .. }) {
                assert_eq!(length, HELLO_BYTES);
            }
            assert!(length <= HELLO_BYTES);
        }
        // The longest description there can be.
        let longest = Message::Accept {
            call: u64::MAX,
            session: u64::MAX,
            from: Description {
                name: "x".repeat(200),
                sends: Some(stereo()),
                clock: ClockState::default(),
            },
        };
        assert!(longest.write(&mut [0; MAX_BYTES]) <= HELLO_BYTES);
    }

    #[test]
    fn a_name_that_could_drive_a_terminal_is_refused_and_ours_is_cleaned() {
        assert_eq!(clean_name("A\x1b[2J\nB"), "A[2JB");
        assert_eq!(clean_name(&"é".repeat(40)).len(), 64);
        let mut out = [0; MAX_BYTES];
        let message = Message::Accept {
            call: 1,
            session: 1,
            from: Description {
                name: "AB".into(),
                ..Default::default()
            },
        };
        let length = message.write(&mut out);
        out[length - 1] = 0x1b;
        assert_eq!(Message::read(&out[..length]), None);
    }

    #[test]
    fn the_first_byte_tells_what_a_datagram_is() {
        assert_eq!(classify(&[0x80, 97]), Datagram::Rtp);
        assert_eq!(classify(&[0x80, 0x80 | 97]), Datagram::Rtp);
        assert_eq!(classify(&[0x80, 200]), Datagram::Rtcp);
        assert_eq!(classify(&[0x81, 205]), Datagram::Rtcp);
        for other in [
            &[][..],
            &[0x80],
            &[10],
            &[0, 1],
            &[22, 0xfe],
            &[10, 65, 87, 0, 1, 1],
        ] {
            assert!(
                matches!(classify(other), Datagram::Other | Datagram::Rtp),
                "{other:?}"
            );
        }
        assert_eq!(classify(&[22, 0xfe]), Datagram::Other);
    }

    #[test]
    fn formats_out_of_bounds_are_not_valid() {
        assert!(stereo().is_valid());
        assert_eq!(stereo().audio_bytes(), 288);
        assert_eq!(stereo().packet_ns(), 1_000_000);
        assert_eq!(stereo().bits_per_second(), 2_624_000);
        let bad = |change: fn(&mut Format)| {
            let mut format = stereo();
            change(&mut format);
            assert!(!format.is_valid(), "{format:?}");
        };
        bad(|f| f.channels = 0);
        bad(|f| f.channels = 9);
        bad(|f| f.frames = 0);
        bad(|f| f.frames = 24);
        bad(|f| f.sample_rate = 0);
        bad(|f| f.sample_rate = 50_000);
        bad(|f| f.sample_rate = u32::MAX);
        bad(|f| f.payload_type = 200);
        bad(|f| f.payload_type = 72);
    }
}
