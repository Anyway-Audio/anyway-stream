// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sends one stream: paces its packets by the clock, announces it, and
//! withdraws the announcement when it ends.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use crate::am824::ChannelStatus;
use crate::clock::{ClockModel, MediaClock};
use crate::keepalive::group::GroupReporter;
use crate::keepalive::{KeepAlive, KeepAliveReader, Watcher};
use crate::net::{self, local_now_ns};
use crate::passed_on::PassedOn;
use crate::proto::fmtp::FormatParameters;
use crate::proto::pcm::Encoding;
use crate::proto::ptp::ClockIdentity;
use crate::proto::rtp::HEADER_LEN as RTP_HEADER_LEN;
use crate::proto::sap;
use crate::proto::sdp::{DupError, Duplicates, RefClock, StreamInfo, Words};
use crate::ptp_service::{GrandmasterQuality, PtpService, StatusSnapshot};
use crate::ring::Snapshot;
use crate::sender::Packetizer;
use crate::sleep::{self, SleepCursor};

/// The rate streams are sent at unless [`SendConfig::sample_rate`] says
/// otherwise.
pub const SAMPLE_RATE: u32 = 48_000;
/// 1 ms at 48 kHz, the packet time every AES67 device accepts: the
/// packet length unless [`SendConfig::frames_per_packet`] says otherwise.
pub const FRAMES_PER_PACKET: u32 = 48;
/// The rates a stream may be sent at: AES67's three (48 kHz required,
/// 44.1 and 96 kHz recommended: clause 7.1) and the doubles of 88.2 and
/// 96 kHz. Each is tested on loopback only.
pub const SEND_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// The most audio a packet may carry, in bytes: AES67 clause 6.3, for a
/// 1,500-byte Ethernet MTU with no fragmentation.
pub const MAX_PAYLOAD_BYTES: usize = 1440;
/// The default packet's frames, for the tests written for it.
#[cfg(test)]
const FRAMES: i64 = FRAMES_PER_PACKET as i64;
const SAP_INTERVAL_NS: i64 = 30_000_000_000;
/// Announce often at first so a listener finds the stream quickly.
const SAP_BURST_S: [i64; 5] = [1, 2, 4, 8, 16];
/// The time to live of a stream sent to a multicast group, unless
/// [`SendConfig::ttl`] says otherwise.
const MULTICAST_TTL: u8 = 32;
/// How far from its time a packet may be, either way, before the sender
/// takes it that this machine stalled or the clock stepped, and rejoins
/// the present.
const RESYNC_NS: i64 = 100_000_000;
/// AES67-2023 clause 7.5's limit on how far a sender may be from its
/// timing: this many packet times, or [`LATE_LIMIT_NS`] if that is less.
const LATE_LIMIT_PACKETS: i64 = 17;
/// See [`LATE_LIMIT_PACKETS`].
const LATE_LIMIT_NS: i64 = 17_000_000;

/// How late a packet of `frames` frames at `sample_rate` may leave: 100 ms
/// with the late burst ([`SendConfig::late_burst`]), else AES67-2023
/// clause 7.5's limit.
fn latest_ns(late_burst: bool, frames: i64, sample_rate: u32) -> i64 {
    if late_burst {
        return RESYNC_NS;
    }
    (LATE_LIMIT_PACKETS * frames * 1_000_000_000 / i64::from(sample_rate)).min(LATE_LIMIT_NS)
}
/// The most legs a stream is sent on: one, or two for SMPTE ST 2022-7.
const MAX_LEGS: usize = 2;
/// The `a=mid` of each leg of a stream sent on two, in order.
const LEG_MIDS: [&str; MAX_LEGS] = ["primary", "secondary"];

/// How many times 48 kHz (or 44.1 kHz) the rate is, if it is one of
/// [`SEND_RATES`].
fn rate_multiple(sample_rate: u32) -> Option<u32> {
    let base = if sample_rate.is_multiple_of(48_000) {
        48_000
    } else {
        44_100
    };
    SEND_RATES
        .contains(&sample_rate)
        .then_some(sample_rate / base)
}

/// The frames in a packet of one of the packet times AES67 names (Table 2
/// of clause 7.2.2), given as its designator in microseconds: 125, 250,
/// 333, 1000 or 4000. As AES67 counts them (7.2.1, and Annex G.2.2): the
/// sample count of the 48 kHz packet, times the rate's multiple of 48 kHz
/// or of 44.1 kHz. So "1000" at 44.1 kHz is 48 frames (about 1.088 ms),
/// and at 96 kHz 96 frames. `None` for another designator, or a rate not
/// in [`SEND_RATES`].
pub fn frames_for_packet_time(sample_rate: u32, packet_time_us: u32) -> Option<u32> {
    let frames_at_48k = match packet_time_us {
        125 => 6,
        250 => 12,
        333 => 16,
        1000 => 48,
        4000 => 192,
        _ => return None,
    };
    Some(frames_at_48k * rate_multiple(sample_rate)?)
}

/// Whether a stream may be sent in this form: `sample_rate` one of
/// [`SEND_RATES`]; a packet of `frames_per_packet` frames from AES67's
/// shortest packet time to its longest (125 µs to 4 ms, counted as
/// [`frames_for_packet_time`] counts them); 1 to 8 channels, or more in a
/// packet shorter than 1 ms (ST 2110-30 levels C and CX send 9 to 64 and 9
/// to 32 channels in 125 µs packets); and no more than
/// [`MAX_PAYLOAD_BYTES`] of audio in a packet. A 48 kHz L24 1 ms stream
/// of 0 or more than 8 channels is refused as [`check_channels`] refuses
/// it ([`SendError::Channels`]); more than 8 at another 1 ms or longer
/// format is a [`SendError::Format`] that says shorter packets allow more.
///
/// AM824 (SMPTE ST 2110-31) is sent only as whole AES3 signals (an even
/// channel count, 6.1), at 44.1, 48 or 96 kHz (5.5), in packets of 1 ms or
/// 125 µs (Table 1's values that Anyway Stream sends); anything else is a
/// [`SendError::Format`].
pub fn check_format(
    sample_rate: u32,
    encoding: Encoding,
    channels: u16,
    frames_per_packet: u32,
) -> Result<(), SendError> {
    let Some(multiple) = rate_multiple(sample_rate) else {
        return Err(SendError::Format(format!(
            "a stream is not sent at {sample_rate} Hz: the rates sent are 44100, 48000, \
             88200, 96000, 176400 and 192000 Hz"
        )));
    };
    if channels == 0 {
        return Err(SendError::Channels);
    }
    let (shortest, one_ms, longest) = (6 * multiple, 48 * multiple, 192 * multiple);
    if encoding == Encoding::Am824 {
        if !matches!(sample_rate, 44_100 | 48_000 | 96_000) {
            return Err(SendError::Format(format!(
                "AM824 is not sent at {sample_rate} Hz: SMPTE ST 2110-31 carries 44100, 48000 \
                 and 96000 Hz"
            )));
        }
        if !channels.is_multiple_of(2) {
            return Err(SendError::Format(format!(
                "AM824 is sent as whole AES3 signals, two subframes each: {channels} is odd"
            )));
        }
        if frames_per_packet != one_ms && frames_per_packet != shortest {
            return Err(SendError::Format(format!(
                "AM824 is sent in packets of 1 ms ({one_ms} frames) or 125 µs ({shortest} \
                 frames) at {sample_rate} Hz, not {frames_per_packet} frames"
            )));
        }
    }
    if frames_per_packet < shortest || frames_per_packet > longest {
        return Err(SendError::Format(format!(
            "a packet of {frames_per_packet} frames at {sample_rate} Hz is not sent: packet \
             times from 125 µs ({shortest} frames) to 4 ms ({longest} frames) are"
        )));
    }
    if channels > 8 && frames_per_packet >= one_ms {
        // 48 kHz L24 1 ms keeps the refusal it always had, word for word.
        if (sample_rate, encoding, frames_per_packet)
            == (SAMPLE_RATE, Encoding::L24, FRAMES_PER_PACKET)
        {
            return Err(SendError::Channels);
        }
        return Err(SendError::Format(format!(
            "{channels} channels in packets of {frames_per_packet} frames at {sample_rate} Hz: \
             more than 8 channels are sent only in packets shorter than 1 ms ({one_ms} frames), \
             as ST 2110-30 levels C and CX send them; 1 to 8 at this packet time"
        )));
    }
    let bytes = encoding.payload_bytes(frames_per_packet as usize * channels as usize);
    if bytes > MAX_PAYLOAD_BYTES {
        return Err(SendError::Format(format!(
            "{channels} channels of {} in packets of {frames_per_packet} frames is {bytes} bytes \
             of audio a packet, over the {MAX_PAYLOAD_BYTES} AES67 allows (clause 6.3): send \
             fewer channels or a shorter packet time",
            encoding.name()
        )));
    }
    Ok(())
}

/// What [`SendSession::send_next`] does about a sleep of the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Nothing to do: send as usual.
    Send,
    /// The machine slept and the clock service has not acted on it and
    /// relocked yet: send nothing.
    Hold,
    /// The service has a time again, given after the sleep: take it and
    /// time the stream afresh from it.
    Reanchor,
    /// Free-running: the machine slept this long; move the model on by it.
    Reseed(i64),
}

/// A sleep a session timed by PTP is holding for: the record's count of
/// sleeps the service must have acted on.
#[derive(Debug, Clone, Copy)]
struct Hold {
    sleeps: u64,
}

/// Decides [`Gate`] from what the session saw of the process's record of
/// sleeps and what the clock service's snapshot says, call by call. Pure.
///
/// A session timed by PTP holds from the sleep it saw until the service
/// has acted on that same sleep ([`StatusSnapshot::resumes`] has reached
/// the record's count) and is locked again, so at a time given after it
/// (the service gives none from the pass that acts on a sleep until it has
/// a new one). Nothing else ends a hold: a service locked below that count
/// has run no pass since the wake, so its snapshot and time are from
/// before the sleep, however long that lasts. The service and the session
/// read one record, so they cannot disagree on whether there was a sleep.
#[derive(Debug, Clone, Copy, Default)]
struct ResumeGate {
    holding: Option<Hold>,
    /// Calls that held, each a packet's time.
    held: u64,
    /// Sleeps acted on.
    resumes: u64,
}

impl ResumeGate {
    /// `sign`: a sleep the session saw this call, as
    /// the record's count up to it and how long it was. `timed`: whether a
    /// PTP service times the stream. `status`: its snapshot, `None` if a
    /// write was under way or there is no service. `has_time`: whether its
    /// time, read after the snapshot, was there to take.
    fn step(
        &mut self,
        sign: Option<(u64, i64)>,
        timed: bool,
        status: Option<StatusSnapshot>,
        has_time: bool,
    ) -> Gate {
        if !timed {
            return match sign {
                Some((_, slept)) => {
                    self.resumes += 1;
                    Gate::Reseed(slept)
                }
                None => Gate::Send,
            };
        }
        if let Some((sleeps, _)) = sign {
            if self.holding.is_none() {
                self.resumes += 1;
            }
            // Another sleep while holding: wait for that one too.
            self.holding = Some(Hold { sleeps });
        }
        let Some(hold) = self.holding else {
            return Gate::Send;
        };
        let acted = status.is_some_and(|status| status.locked && status.resumes >= hold.sleeps);
        if acted && has_time {
            self.holding = None;
            return Gate::Reanchor;
        }
        self.held += 1;
        Gate::Hold
    }
}

/// The multicast address a stream is sent to when none is given: in the
/// range Dante devices accept (239.69.x.x), and settled by the sender's
/// address and the stream's name, so that it is the same every run and two
/// streams from one machine do not share an address: hardly ever, as it is
/// 16 bits of a hash. When two streams of one program do,
/// [`SendSession::warnings`] of the second says so.
pub fn default_group(interface: Ipv4Addr, name: &str) -> Ipv4Addr {
    let hash = stream_hash(interface, name);
    let folded = (hash ^ (hash >> 16) ^ (hash >> 32) ^ (hash >> 48)) as u16;
    Ipv4Addr::new(239, 69, (folded >> 8) as u8, folded as u8)
}

/// Where this process's open streams are sent, for [`InUse::take`].
static IN_USE: Mutex<Vec<Goes>> = Mutex::new(Vec::new());

/// Where one leg of a stream goes (from, to and the port), its session id and
/// its name.
#[derive(Clone, PartialEq)]
struct Goes((Ipv4Addr, Ipv4Addr, u16), u64, String);

/// A leg's place among [`IN_USE`], for as long as this lives.
struct InUse(Goes);

impl InUse {
    /// Notes that stream `name` is sent `from` an interface `to` an address and port, with
    /// what to say if another stream of this process is already: a receiver of either gets the
    /// packets of both. No address is changed for it, as receivers may be set to it by hand.
    /// Another program's streams are not known here.
    /// One of the same session id is the same stream, opened again before it
    /// is closed, whatever its name is now.
    fn take(
        from: Ipv4Addr,
        to: Ipv4Addr,
        port: u16,
        stream: &StreamInfo,
    ) -> (InUse, Option<String>) {
        let sent = Goes((from, to, port), stream.session_id, stream.name.clone());
        let mut all = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        let other = all
            .iter()
            .find(|other| other.0 == sent.0 && other.1 != sent.1);
        let said = other.map(|other| {
            format!(
                "\"{}\" is sent there too, to {to}:{port}: a receiver of one gets the packets of \
                 both. Give one of them another group",
                anyway_stream_proto::text::shown(&other.2)
            )
        });
        all.push(sent.clone());
        (InUse(sent), said)
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        let mut all = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = all.iter().position(|sent| *sent == self.0) {
            all.swap_remove(index);
        }
    }
}

/// The number that identifies a sent stream's session (the `o=` line). A
/// receiver takes a new number for a new stream, so it must not change
/// from run to run.
pub fn session_id(interface: Ipv4Addr, name: &str) -> u64 {
    let hash = stream_hash(interface, name);
    ((hash ^ (hash >> 32)) as u32).max(1) as u64
}

/// A hash (FNV-1a) of what tells one sent stream from another: the address
/// it is sent from and its name.
fn stream_hash(interface: Ipv4Addr, name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in interface.octets().iter().chain(name.as_bytes()) {
        hash = (hash ^ *byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Where a stream's audio comes from.
pub trait PacketSource {
    /// Fills one packet's samples, for the packet whose first frame is
    /// nominally the one given, and returns the frame its first sample was
    /// really taken at: a tone is "taken" now, captured audio was taken a
    /// little while ago.
    fn fill(
        &mut self,
        frame: i64,
        model: &ClockModel,
        media: &MediaClock,
        samples: &mut [f32],
    ) -> i64;

    /// The sample rate and channels of the only streams it can fill, for a
    /// source that has them fixed; `None` (the default) when it takes any,
    /// or was made for its stream. A stream of another format is refused
    /// ([`SendSession::accepts`]), and sent as silence.
    fn format(&self) -> Option<(u32, u16)> {
        None
    }

    /// Whether the packet last filled is not to be sent, asked after each
    /// [`PacketSource::fill`]: its sequence number and time pass, so a
    /// receiver sees a packet lost ([`SendCounts::left_out`]). `false` (the
    /// default): every packet is sent. A source that wraps another passes
    /// this on, as it does [`PacketSource::format`].
    fn left_out(&self) -> bool {
        false
    }
}

/// Whether `source` can fill a stream of `rate` and `channels`.
pub(crate) fn fits(source: &dyn PacketSource, rate: u32, channels: usize) -> bool {
    source
        .format()
        .is_none_or(|(r, c)| r == rate && usize::from(c) == channels)
}

/// A sine wave, the same on every channel.
pub struct Tone {
    amplitude: f64,
    phase_step: f64,
    phase: f64,
    channels: usize,
}

impl Tone {
    /// A sine tone of `frequency` Hz at `level_db` dBFS (negative for below
    /// full scale), the same on every one of `channels` channels, at
    /// `sample_rate` frames per second.
    pub fn new(frequency: f64, level_db: f64, sample_rate: u32, channels: usize) -> Tone {
        Tone {
            amplitude: 10f64.powf(level_db / 20.0),
            phase_step: std::f64::consts::TAU * frequency / sample_rate as f64,
            phase: 0.0,
            channels,
        }
    }
}

impl PacketSource for Tone {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        for frame_samples in samples.chunks_exact_mut(self.channels) {
            frame_samples.fill((self.amplitude * self.phase.sin()) as f32);
            self.phase = (self.phase + self.phase_step) % std::f64::consts::TAU;
        }
        frame
    }
}

/// The stream to send. Made with [`SendConfig::new`], then changed field
/// by field: it is `non_exhaustive`, so that a field added later does not
/// break its callers. It has no `Default`, as a stream's name and channel
/// count have no honest default.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SendConfig {
    /// The stream's name, as announced (the SDP `s=` line).
    pub name: String,
    /// The address to send to; by default a multicast group settled by
    /// the sender's address and the stream's name (see [default_group]);
    /// [`SendSession::stream`] says which it is.
    /// A unicast address may be given (ST 2110-10 clause 6.5): the stream
    /// is then not announced over SAP, and its description
    /// ([`SendSession::description`]) has no time to live on its `c=`
    /// line.
    pub destination: Option<Ipv4Addr>,
    /// The UDP port the stream is sent to; 5004 from [`SendConfig::new`].
    pub port: u16,
    /// Channels in the stream: 1 to 8 for 48 kHz L24 in 1 ms packets (see
    /// [`check_channels`]); more are allowed at other formats.
    pub channels: u16,
    /// The PTP domain of the clock service given with it, which must be
    /// the service's own (see [check_clock]). Unused when free-running.
    pub domain: u8,
    /// The number that identifies the stream's session (the `o=` line), 1
    /// to `u32::MAX`. `None`: one settled by the sender's address and the
    /// stream's name (see [session_id]), which changes when either does.
    ///
    /// A session is its id together with the origin address in the `o=`
    /// line, the sender's interface address unless [`SendConfig::origin`]
    /// gives another. So a stream
    /// opened again with the same id from the same address (after a
    /// restart, a new destination or a new name) is the same session to a
    /// receiver, announced with a newer version. From another address it
    /// is a different session to receivers, whatever the id: receivers,
    /// this crate's [`crate::browse::Browser`] among them, know a session
    /// by its origin and id.
    ///
    /// The version is the TAI time in whole seconds when the stream was
    /// opened, or, if this process has taken a version of this session
    /// (this id from this address, at an open, announced or not) at that
    /// second or later, one higher than the last it took: so each open, and each change of grandmaster
    /// while it is open, is a higher version than the one before, and
    /// two opens within a second are told apart. A new process (or one
    /// that opens it for the first time) has no such memory: it starts
    /// from the time, and so announces a higher version than the run
    /// before if the system clock is right, and the run before had not
    /// raised the version more than once a second. In a process the
    /// versions of a session are unique and strictly rising, and none is
    /// below one the process has taken (and forgotten) for any session.
    pub session_id: Option<u64>,
    /// The address in the session's `o=` line. `None`: the interface's own,
    /// as [`SendConfig::session_id`] describes. Given, with the session id,
    /// by a computer that takes over a stream another one sent, so that a
    /// receiver that knows a session by that line takes it as the same one,
    /// or by one whose own address changed.
    ///
    /// Only that line changes. The source filter names the address the
    /// packets come from, and the SAP packet says who announces it. This
    /// crate's [`crate::browse::Browser`] knows an announced session by
    /// who announces it, so to it a stream taken over is still another one.
    ///
    /// Refused ([`SendError::Origin`]) when it is no address of a host:
    /// 0.0.0.0, a multicast group or 255.255.255.255, or a loopback address
    /// on an interface that is not loopback.
    pub origin: Option<Ipv4Addr>,
    /// The sample rate, in hertz: [`SAMPLE_RATE`] (48 kHz) unless changed;
    /// one of [`SEND_RATES`] (see [check_format]).
    pub sample_rate: u32,
    /// The sample encoding: L24 unless changed.
    pub encoding: Encoding,
    /// The frames in each packet: [`FRAMES_PER_PACKET`] (1 ms at 48 kHz)
    /// unless changed. [`frames_for_packet_time`] gives the count for one
    /// of AES67's packet times at a rate.
    pub frames_per_packet: u32,
    /// A second leg: every packet is sent on it too (SMPTE ST 2022-7), and
    /// the stream is announced as one duplicated stream. `None` unless
    /// changed: the stream is sent once. See [`SecondaryLeg`].
    pub secondary: Option<SecondaryLeg>,
    /// The RTP payload type, 96 to 127 (the dynamic range, RFC 3551 6);
    /// another is refused ([`SendError::PayloadType`]). `None` unless
    /// changed: the encoding's own ([`Encoding::default_payload_type`]),
    /// 97 for L16 and L24, 120 for L20 and 122 for F32. A receiver that
    /// reads the description takes the format from it, not from the
    /// payload type (AES67 clause 8.4); the distinct defaults keep a
    /// receiver set up by hand for L24 from playing another format whose
    /// packets are the same length.
    pub payload_type: Option<u8>,
    /// The `a=fmtp` parameters of the description: a channel order (SMPTE
    /// ST 2110-30 clause 6.2.2), and the timestamp mode and transmission
    /// delay (ST 2110-10 clause 8.7). None unless changed: no `a=fmtp`
    /// line is written, as before. A channel order must declare as many
    /// channels as the stream has ([`SendError::ChannelOrder`]).
    pub format_parameters: FormatParameters,
    /// The session's keywords, written as one `a=keywds:` line at session
    /// level (RFC 8866 clause 6.1), as a Dante device writes `a=keywds:Dante`.
    /// `None` unless changed: no such line. At most 64 bytes, no NUL, CR or
    /// LF ([`SendError::Keywords`]).
    pub keywords: Option<String>,
    /// The channels' names, written as the media `i=` line as a Dante
    /// device writes it: `i=2 channels: Amp L, Amp R`. Empty unless changed:
    /// no such line. Otherwise exactly [`SendConfig::channels`] names,
    /// each 1 to 31 bytes, none with a comma, NUL, CR or LF
    /// ([`SendError::ChannelNames`]).
    pub channel_names: Vec<String>,
    /// Always name the grandmaster in the description, even when its
    /// time is traceable. `false` unless changed: a stream timed by a
    /// grandmaster whose Announce says its time is traceable (ST 2110-10
    /// clause 8.2: PTP timescale, timeTraceable, clockAccuracy 250 ns or
    /// better; [`GrandmasterQuality::signals_traceable`]) is described by
    /// its grandmaster and domain (as AES67-2018 clause 8.2 requires) and
    /// then, on a second line, `a=ts-refclk:ptp=IEEE1588-2008:traceable`
    /// (as ST 2110-10 clause 8.2 requires); otherwise by its grandmaster
    /// and domain only. `true` leaves out the traceable line whatever the
    /// grandmaster says, for receivers that take only one `ts-refclk`.
    pub name_grandmaster: bool,
    /// The time to live of the stream's packets, 1 to 255: how many routers
    /// they may pass (1: none; 0 is taken as 1). `None` unless changed: 32 for a multicast
    /// group, and the system's own for a unicast address. A multicast
    /// stream's is stated in its description (the `c=` line), and its
    /// announcements have the same.
    pub ttl: Option<u8>,
    /// Whether a sender woken late sends every packet that fell due
    /// meanwhile, back to back, unless it is more than 100 ms late. `true`
    /// unless changed: a receiver whose buffer is deep enough then loses
    /// nothing. This departs from AES67-2023 clause 7.5
    /// (`aes67.late-burst` in `docs/conformance`).
    ///
    /// `false` keeps that clause's limit: no packet leaves later than 17
    /// packet times after it was due, or 17 ms if that is less. The packets
    /// later than that are skipped, as after a stall
    /// ([`SendSession::stalled_packets`]), and are a gap at every receiver;
    /// those within the limit still go. An ordinary computer without
    /// real-time scheduling is woken later than that now and then
    /// (`docs/how-it-works.md`). The time is looked at just before the
    /// packet is made: a thread held up between that and the send is late
    /// by that much more.
    pub late_burst: bool,
    /// Whether a stream whose packets are larger than its interface takes
    /// whole (its MTU: a VPN's is often 1,420 bytes) is sent all the same,
    /// each packet in fragments, with a warning ([`SendSession::warnings`]).
    /// `true` by default. SMPTE ST 2110-10 clause 6.3 forbids fragments, and
    /// AES67 lets a receiver ignore them. `false` refuses it
    /// ([`SendError::TooLarge`]), and on Linux and Windows sets the DF bit,
    /// so that no router makes fragments either.
    ///
    /// Either way a stream does not stop when the network says that a later
    /// link does not take its packets (ICMP type 3, code 4), which AES67-2023
    /// 6.1.2 says a sender should: anyone can send that message, and nobody
    /// on the network may stop a show. On Linux such a message changes
    /// nothing; what macOS and Windows make of one is not known.
    pub fragments: bool,
    /// The stream's SSRC, and with it packets numbered from the media
    /// clock: the packet whose place in the stream begins at media frame `f`
    /// has the sequence number `f / frames_per_packet`, taken from the full
    /// count of frames since the PTP epoch (not from its 32-bit timestamp),
    /// modulo 2^16. `None` unless changed: both start at random, and the
    /// numbers count up from there.
    ///
    /// Several computers that follow one PTP leader and send the same audio
    /// under one configuration then make the same packets, byte for byte,
    /// and one that is opened again goes on with the stream it sent before:
    /// a receiver counts the packets between as lost.
    ///
    /// Give each stream a number of its own, and the same one each time. A
    /// clock that steps takes the numbers with it, forward and back, as it
    /// does the timestamps: after a step back, numbers sent before come
    /// again, with other audio. A receiver of this crate that takes the
    /// stream on two paths ([`SendConfig::secondary`]) may then be silent for
    /// as long as the step was (`docs/how-it-works.md`). Free-running, the packets are numbered from
    /// the model given.
    pub numbered: Option<u32>,
    /// What is done about a unicast receiver that is gone (AES67-2023
    /// clause 6.3), each leg's for itself; nothing for a multicast stream.
    /// [`KeepAlive::Watch`] unless changed, which tells and never stops: see
    /// [`crate::keepalive`].
    pub keep_alive: KeepAlive,
    /// Whether RTCP sender reports go to a unicast receiver, on the port
    /// after the stream's, about every 5 s. `true` unless changed. Without
    /// them a receiver's reports prove nothing, and only pings and a refused
    /// port tell of it. For a receiver that uses that port for something
    /// else.
    pub reports: bool,
    /// Whether RTCP sender reports go to a multicast group too, on the port
    /// after the stream's, about every 5 s (AES67-2023 clause 6.3, a
    /// "should"). `false` unless changed: a receiver is to believe a report
    /// before the description (RFC 7273 section 5.2), and the standards do not
    /// agree on the time scale of its time. It is PTP's time in UTC here
    /// (RFC 3550 section 6.4.1). Receivers of this crate ignore it.
    pub multicast_reports: bool,
    /// The mark of a stream this computer passes on from another network
    /// (see [`crate::passed_on`]): one more line at the end of the
    /// description. `None` unless changed: the description is as ever.
    pub passed_on: Option<PassedOn>,
}

/// The second leg of a stream sent twice, as SMPTE ST 2022-7 (clause 6)
/// has it: every RTP packet is built once and the same bytes, header and
/// payload, are sent on both legs, normally out of two interfaces on two
/// networks. Made with [`SecondaryLeg::new`], then changed field by field.
///
/// The stream is then announced as one description with an
/// `a=group:DUP` of two media sections, `primary` and `secondary` (ST
/// 2110-10 clause 8.5; RFC 7104), and the same SAP packet, its origin the
/// first leg's address, is sent on both legs. The two legs may not share
/// both the source address and the destination group, whatever their
/// ports (ST 2110-10 clause 8.5 tells copies apart by address):
/// [`SendError::Legs`].
///
/// Limits: the PTP clock service given to [`SendSession::open`] runs on
/// one interface, normally the first leg's; both legs name its
/// grandmaster. Tested on loopback only, and against Anyway Stream only.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SecondaryLeg {
    /// The address the second leg is sent from (its interface).
    pub interface: Ipv4Addr,
    /// The address it is sent to (a multicast group, or a unicast
    /// address as [`SendConfig::destination`] may be); by default the one settled by
    /// its own address and the stream's name ([`default_group`]), which is
    /// the first leg's group when both legs are on one address: give one
    /// then.
    pub destination: Option<Ipv4Addr>,
    /// The port it is sent to; by default the first leg's.
    pub port: Option<u16>,
}

impl SecondaryLeg {
    /// A second leg sent from `interface`, to its default group and the
    /// first leg's port.
    pub fn new(interface: Ipv4Addr) -> SecondaryLeg {
        SecondaryLeg {
            interface,
            destination: None,
            port: None,
        }
    }
}

impl SendConfig {
    /// A stream of `channels` channels named `name`, sent as existing
    /// callers sent theirs: to the group and with the session id settled
    /// by the sender's address and the name, on port 5004 (AES67's), timed
    /// on PTP domain 0, as L24 at 48 kHz in 1 ms packets.
    pub fn new(name: impl Into<String>, channels: u16) -> SendConfig {
        SendConfig {
            name: name.into(),
            destination: None,
            port: 5004,
            channels,
            domain: 0,
            session_id: None,
            origin: None,
            sample_rate: SAMPLE_RATE,
            encoding: Encoding::L24,
            frames_per_packet: FRAMES_PER_PACKET,
            secondary: None,
            payload_type: None,
            format_parameters: FormatParameters::default(),
            keywords: None,
            channel_names: Vec::new(),
            name_grandmaster: false,
            ttl: None,
            late_burst: true,
            fragments: true,
            numbered: None,
            keep_alive: KeepAlive::default(),
            reports: true,
            multicast_reports: false,
            passed_on: None,
        }
    }
}

/// A stream whose packets are larger than its interface takes whole: what
/// it says is what to do.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TooLarge {
    /// The interface, by name.
    pub interface: String,
    /// The largest IP datagram it takes whole, bytes.
    pub mtu: u32,
    /// The stream's, with its IP and UDP headers, bytes.
    pub packet: u32,
    /// The most channels that fit at the stream's packet time; 0 for none.
    pub channels: u16,
    /// Whether a stream can have a shorter packet time than this one.
    shorter: bool,
}

impl TooLarge {
    fn check(stream: &StreamInfo, interface: String, mtu: u32) -> Option<TooLarge> {
        const HEADERS: usize = 20 + 8 + RTP_HEADER_LEN;
        let bytes = |channels: usize| {
            let samples = stream.frames_per_packet as usize * channels;
            HEADERS + stream.encoding.payload_bytes(samples)
        };
        let packet = bytes(usize::from(stream.channels));
        if packet <= mtu as usize {
            return None;
        }
        // AM824's subframes go in pairs.
        let step = if stream.encoding == Encoding::Am824 {
            2
        } else {
            1
        };
        let fits = (0..stream.channels)
            .rev()
            .find(|&n| n % step == 0 && bytes(usize::from(n)) <= mtu as usize);
        let shortest = frames_for_packet_time(stream.sample_rate, 125).unwrap_or(1);
        Some(TooLarge {
            interface,
            mtu,
            packet: packet as u32,
            channels: fits.unwrap_or(0),
            shorter: stream.frames_per_packet > shortest,
        })
    }
}

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the stream's packets are {} bytes and interface {} takes {} (its MTU)",
            self.packet, self.interface, self.mtu
        )?;
        match (self.shorter, self.channels) {
            (true, 0) => f.write_str(": give it a shorter packet time"),
            (true, n) => write!(
                f,
                ": give it a shorter packet time, or at most {n} channels"
            ),
            (false, 0) => f.write_str(": send it by another interface"),
            (false, n) => write!(f, ": give it at most {n} channels"),
        }
    }
}

/// Whether the packets of `stream` are larger than the interface that has
/// `interface` takes whole; `None` when they are not, or the system does
/// not say. What [`SendSession::open`] warns of or refuses
/// ([`SendConfig::fragments`]), for a host that opens its sends elsewhere.
pub fn too_large_for(interface: Ipv4Addr, stream: &StreamInfo) -> Option<TooLarge> {
    let (name, mtu) = net::interface_mtu(interface)?;
    TooLarge::check(stream, name, mtu)
}

/// Why a stream could not be sent.
#[derive(Debug)]
#[non_exhaustive]
pub enum SendError {
    /// The channel count is not allowed for the format (see
    /// [`check_channels`]).
    Channels,
    /// An address no stream is sent to: neither a multicast group nor a
    /// unicast address (0.0.0.0/8, 240.0.0.0/4 with 255.255.255.255, or
    /// the subnet broadcast address of the interface it would leave by).
    /// The name is from when only multicast was sent.
    NotMulticast(Ipv4Addr),
    /// The destination is in 224.0.0.0/24 or 224.0.1.0/24, the multicast
    /// control blocks, which a media sender must not send to (ST 2110-10
    /// clause 6.5).
    ControlBlock(Ipv4Addr),
    /// Its packets are larger than its interface takes whole, and are not to
    /// be sent in fragments ([`SendConfig::fragments`]).
    TooLarge(TooLarge),
    /// A socket or other operating system call failed.
    Io(io::Error),
    /// The clock service given has no lock: a stream sent now would carry
    /// timestamps no receiver could place.
    NoLock,
    /// The stream asks for a PTP domain the clock service does not follow.
    Domain {
        /// The domain the stream asked for.
        asked: u8,
        /// The domain the clock service follows.
        service: u8,
    },
    /// An address for the session's `o=` line ([`SendConfig::origin`]) that
    /// is no address of a host.
    Origin(Ipv4Addr),
    /// A session id of 0, or one past 32 bits, which SDP readers do not
    /// all take.
    SessionId(u64),
    /// A capture source was asked to read a capture buffer it cannot: the
    /// text says why.
    Capture(String),
    /// A rate, packet time or packet size that is not sent (see
    /// [check_format]): the text says why.
    Format(String),
    /// The two legs of a stream sent twice ([`SendConfig::secondary`])
    /// cannot be one duplicated stream: most often they share both the
    /// source address and the destination group (whatever the ports),
    /// which ST 2110-10 clause 8.5 bars.
    Legs(DupError),
    /// One leg of a stream sent twice to a multicast group and the other
    /// to a unicast address: refused, as such a stream could be announced
    /// (SAP) on one leg only.
    MixedLegs,
    /// A payload type ([`SendConfig::payload_type`]) outside 96 to 127,
    /// the range for dynamic payload types (RFC 3551 6).
    PayloadType(u8),
    /// A channel order ([`SendConfig::format_parameters`]) that does not
    /// declare the stream's channels, one for one (SMPTE ST 2110-30
    /// clause 6.2.2): the channels it declares, and the stream's.
    ChannelOrder {
        /// The channels the order declares.
        declared: u32,
        /// The stream's channels.
        channels: u16,
    },
    /// Channel names ([`SendConfig::channel_names`]) that are not one for
    /// each channel, or a name of 0 or more than 31 bytes, or with a comma,
    /// NUL, CR or LF (a comma ends a name in the `i=` line, the others end
    /// the line).
    ChannelNames,
    /// Keywords ([`SendConfig::keywords`]) of more than 64 bytes, or with a
    /// NUL, CR or LF.
    Keywords,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Channels => f.write_str(
                "channels must be 1 to 8 (the most a 1 ms L24 packet interoperates with)",
            ),
            SendError::NotMulticast(destination) => {
                write!(
                    f,
                    "{destination} is neither a multicast group nor a unicast address a stream \
                     can be sent to"
                )
            }
            SendError::ControlBlock(destination) => write!(
                f,
                "{destination} is in a multicast control block (224.0.0.0/24 or 224.0.1.0/24), which a media stream must not be sent to (ST 2110-10 clause 6.5)"
            ),
            SendError::TooLarge(why) => write!(
                f,
                "{why}. In fragments it would not keep to SMPTE ST 2110-10 clause 6.3"
            ),
            SendError::Io(error) => error.fmt(f),
            SendError::NoLock => f.write_str("the clock is not locked to a PTP leader"),
            SendError::Domain { asked, service } => write!(
                f,
                "the stream asks for PTP domain {asked}, and the clock service follows domain {service}"
            ),
            SendError::Capture(why) | SendError::Format(why) => f.write_str(why),
            SendError::Legs(DupError::SameDestinationAndSource { .. }) => f.write_str(
                "the two legs have the same source address and the same destination group: \
                 give the second leg another group or another interface (another port is not \
                 enough); copies alike in both source and destination address are barred by \
                 ST 2110-10 clause 8.5",
            ),
            SendError::MixedLegs => f.write_str(
                "one leg is sent to a multicast group and the other to a unicast address: send \
                 both to groups or both to unicast addresses (a unicast stream is not announced \
                 by SAP, so a mixed stream could be announced on one leg only)",
            ),
            SendError::Legs(error) => {
                write!(f, "the two legs cannot be one duplicated stream: {error}")
            }
            SendError::Origin(origin) => write!(
                f,
                "{origin} cannot be a session's origin: it must be the address of a computer \
                 (a loopback address only for a stream sent on loopback)"
            ),
            SendError::SessionId(id) => write!(
                f,
                "session id {id} is out of range: it must be 1 to {}",
                u32::MAX
            ),
            SendError::PayloadType(pt) => write!(
                f,
                "payload type {pt} is out of range: it must be 96 to 127 (dynamic, RFC 3551 \
                 section 6)"
            ),
            SendError::ChannelOrder { declared, channels } => write!(
                f,
                "the channel order declares {declared} channels and the stream has {channels}: \
                 declare each channel once, as an Undefined group (Unn) where it is in none \
                 (SMPTE ST 2110-30 clause 6.2.2)"
            ),
            SendError::ChannelNames => write!(
                f,
                "the channel names must be one for each channel of the stream, none with a \
                 comma, NUL, CR or LF, and be 1 to 31 bytes"
            ),
            SendError::Keywords => write!(
                f,
                "the keywords must be at most 64 bytes, with no NUL, CR or LF"
            ),
        }
    }
}

impl std::error::Error for SendError {}

impl From<io::Error> for SendError {
    fn from(error: io::Error) -> Self {
        SendError::Io(error)
    }
}

/// Whether `name` may be a channel's name ([`SendConfig::channel_names`]):
/// 1 to 31 bytes, no comma (which ends a name in the `i=` line) and no
/// NUL, CR or LF.
pub fn check_channel_name(name: &str) -> Result<(), SendError> {
    crate::proto::sdp::check_channel_name(name).map_err(|_| SendError::ChannelNames)
}

/// Whether `text` may be the stream's keywords ([`SendConfig::keywords`]):
/// at most 64 bytes, no NUL, CR or LF.
pub fn check_keywords(text: &str) -> Result<(), SendError> {
    crate::proto::sdp::check_keywords(text).map_err(|_| SendError::Keywords)
}

/// Whether `names` may be the channel names of a stream of `channels`:
/// none, or one each, every one by [`check_channel_name`].
pub fn check_channel_names(names: &[String], channels: u16) -> Result<(), SendError> {
    if names.is_empty() {
        return Ok(());
    }
    if names.len() != usize::from(channels) {
        return Err(SendError::ChannelNames);
    }
    names.iter().try_for_each(|name| check_channel_name(name))
}

/// Whether a stream may have this many channels.
pub fn check_channels(channels: u16) -> Result<(), SendError> {
    if channels == 0 || channels > 8 {
        return Err(SendError::Channels);
    }
    Ok(())
}

/// Whether a stream may be sent on a clock service: it must be locked
/// (`locked`), and the domain the stream asks for (`asked`) must be the
/// one the service follows (`service`). Another domain is refused first,
/// since waiting for a lock would not mend it.
pub fn check_clock(locked: bool, asked: u8, service: u8) -> Result<(), SendError> {
    if asked != service {
        return Err(SendError::Domain { asked, service });
    }
    if !locked {
        return Err(SendError::NoLock);
    }
    Ok(())
}

/// The session id a stream is given: the caller's, if in range, or else
/// the one derived from the sender's address and the stream's name.
fn chosen_session_id(
    given: Option<u64>,
    interface: Ipv4Addr,
    name: &str,
) -> Result<u64, SendError> {
    match given {
        Some(id) if id == 0 || id > u32::MAX as u64 => Err(SendError::SessionId(id)),
        Some(id) => Ok(id),
        None => Ok(session_id(interface, name)),
    }
}

/// A sending stream's counts, read from any thread through a
/// [`SendCountsReader`] ([`SendSession::counts_reader`]). The send loop
/// publishes them once a packet time, after the packet is sent, with no
/// allocation, lock or wait; on the session's own thread the getters
/// ([`SendSession::sent`], [`SendSession::non_finite`],
/// [`SendSession::subnormal`]) say the same at once.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendCounts {
    /// Packets sent: the same number as [`SendSession::sent`], so a packet
    /// counts once if it left on at least one leg.
    pub packets: u64,
    /// F32 streams only: samples given as NaN or ±infinity and written as
    /// +0.0, counted when encoded, whether or not the packet then left. A
    /// packet built and then held for a sleep of the machine is filled and
    /// encoded again for the next call, and its samples counted again.
    pub non_finite: u64,
    /// F32 streams only: subnormal samples written as 0.0 of the same sign,
    /// counted as `non_finite` is.
    pub subnormal: u64,
    /// As `packets`, for a standard copy of the stream sent beside it: 0,
    /// as no copy is sent yet.
    pub copy_packets: u64,
    /// Packets not sent because their source said so
    /// ([`PacketSource::left_out`]). None of the others count them.
    pub left_out: u64,
}

const SEND_COUNT_WORDS: usize = 5;

impl SendCounts {
    fn words(&self) -> [u64; SEND_COUNT_WORDS] {
        [
            self.packets,
            self.non_finite,
            self.subnormal,
            self.copy_packets,
            self.left_out,
        ]
    }

    fn from_words(w: [u64; SEND_COUNT_WORDS]) -> Self {
        SendCounts {
            packets: w[0],
            non_finite: w[1],
            subnormal: w[2],
            copy_packets: w[3],
            left_out: w[4],
        }
    }
}

/// Reads a sending stream's [`SendCounts`] from any thread, without the
/// session and without a lock, as [`crate::receiver::CountsReader`] reads
/// a receiver's.
#[derive(Clone)]
pub struct SendCountsReader(Arc<Snapshot<SEND_COUNT_WORDS>>);

impl SendCountsReader {
    /// The counts as of the last packet time. Waits out a publication
    /// under way this instant: it loops, yielding, until the send loop is
    /// done, which on a real-time thread of higher priority than the send
    /// loop's can take as long as that loop is kept from running. Use
    /// [`SendCountsReader::try_read`] on such a thread.
    pub fn read(&self) -> SendCounts {
        SendCounts::from_words(self.0.read())
    }

    /// [`SendCountsReader::read`], or `None` if the counts are being
    /// published this instant. Never waits.
    pub fn try_read(&self) -> Option<SendCounts> {
        self.0.try_read().map(SendCounts::from_words)
    }
}

impl fmt::Debug for SendCountsReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SendCountsReader")
            .field(&self.read())
            .finish()
    }
}

/// What one call of [SendSession::send_next] did.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Sent {
    /// How long after it was due the packet left.
    pub late_ns: i64,
    /// Nothing was sent, and the next packet sent rejoins the present:
    /// this machine stalled, or the clock stepped, or the machine slept
    /// (the packet timed before it was kept back), or the session is
    /// holding after a sleep until its clock has a time again. Each call
    /// that holds also adds one to [SendSession::held], which tells holds
    /// apart from resyncs.
    pub resynced: bool,
    /// The clock service follows another grandmaster now, or its time
    /// became or ceased to be traceable (ST 2110-10 clause 8.2), as when the
    /// grandmaster is gone and none has taken over: the
    /// stream's description says so, and has been announced again.
    pub grandmaster_changed: bool,
    /// The packet could not be handed to the network, and was not counted
    /// in [SendSession::sent].
    pub failed: bool,
    /// The packet was not sent because its source said so
    /// ([`PacketSource::left_out`]).
    pub left_out: bool,
    /// The packet was not sent because the receiver is gone, on every leg
    /// ([`SendSession::keep_alive`]): not a failure.
    pub stopped: bool,
}

/// A writer into a buffer of fixed size: it fails, and writes none of what
/// does not fit, when the buffer is full. It never allocates.
struct Bounded<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl fmt::Write for Bounded<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        if end > self.buf.len() {
            return Err(fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// A writer that only adds up the length of what is written to it.
struct Length(usize);

impl fmt::Write for Length {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0 += text.len();
        Ok(())
    }
}

/// The newest version taken of each session (origin and id of its `o=`
/// line) in this process, taken at open whether the stream was announced
/// or not, and raised by the sessions still open.
///
/// Versions are unique for a session in a process, and rise strictly: a
/// first open in a process gets the time in whole seconds, as before, and
/// every version after it, at an open or a grandmaster change, is above
/// all the others. Each is taken by one `fetch_add` on the session's
/// record, so no two calls can return the same, whichever thread they run
/// on and however they interleave.
#[derive(Default)]
struct Versions {
    newest: Mutex<HashMap<(Ipv4Addr, u64), Arc<AtomicU64>>>,
    /// The highest version of any session that has been forgotten (see
    /// [Versions::next]): what a later open of it must stay above, even if
    /// the clock has been set back.
    forgotten: AtomicU64,
}

impl Versions {
    /// The version for the next stream opened with this origin and
    /// session id: above any this process has taken for it, and at least
    /// the time in whole seconds (TAI), so that a restart of the program
    /// announces a higher one than the run before, when the clock is
    /// right. Two opens in the same second get the time and the time
    /// plus one: a receiver that caches by origin and version would take
    /// the second description for the first. Also the cell where the
    /// stream records the versions it goes on to announce (see [raise]).
    ///
    /// Sessions that no stream holds and whose newest version is below the
    /// current second are forgotten here, so that the map does not grow
    /// with the ids a process has used; the highest version forgotten is
    /// kept, and no open is numbered below it, whatever the clock says.
    fn next(&self, origin: Ipv4Addr, session_id: u64, now_s: u64) -> (u64, Arc<AtomicU64>) {
        let mut newest = self
            .newest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Only this lock lets a stream take a cell, so a count of one
        // is the map's own.
        newest.retain(|_, record| {
            let last = record.load(Ordering::Relaxed);
            let keep = Arc::strong_count(record) > 1 || last >= now_s;
            if !keep {
                self.forgotten.fetch_max(last, Ordering::Relaxed);
            }
            keep
        });
        let record = newest.entry((origin, session_id)).or_default();
        let floor = now_s
            .saturating_sub(1)
            .max(self.forgotten.load(Ordering::Relaxed));
        (take(record, floor), record.clone())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.newest.lock().unwrap().len()
    }
}

/// The address in a session's `o=` line: the one given, if it can be a
/// host's, or the interface's.
fn session_origin(given: Option<Ipv4Addr>, interface: Ipv4Addr) -> Result<Ipv4Addr, SendError> {
    match given {
        None => Ok(interface),
        Some(origin)
            if origin.is_unspecified()
                || origin.is_multicast()
                || origin.is_broadcast()
                || (origin.is_loopback() && !interface.is_loopback()) =>
        {
            Err(SendError::Origin(origin))
        }
        Some(origin) => Ok(origin),
    }
}

fn next_version(origin: Ipv4Addr, session_id: u64, now_s: u64) -> (u64, Arc<AtomicU64>) {
    static VERSIONS: OnceLock<Versions> = OnceLock::new();
    VERSIONS
        .get_or_init(Versions::default)
        .next(origin, session_id, now_s)
}

/// A version above `floor` and above every version taken from `record`
/// (the session's cell, shared by the streams of one session that are
/// open), which it raises to it. Wait-free: the record only rises, and
/// each `fetch_add` returns a value no other call gets, so no two calls
/// (an open and a grandmaster change, say) return the same version.
fn take(record: &AtomicU64, floor: u64) -> u64 {
    record.fetch_max(floor, Ordering::Relaxed);
    record.fetch_add(1, Ordering::Relaxed).saturating_add(1)
}

/// A new version for a stream whose version is `own`: see [take].
fn raise(record: &AtomicU64, own: u64) -> u64 {
    take(record, own)
}

/// The stream's description and the SAP packet that carries it, both in
/// buffers made when the stream was opened and never grown.
///
/// A new description is written into the spare buffer and takes the live
/// one's place only once all of it has been written, so a description
/// that does not fit leaves the old announcement as it was.
struct Announcement {
    interface: Ipv4Addr,
    /// The stream, as its first leg is described.
    stream: StreamInfo,
    /// A stream sent on two legs: both, described together. Their session
    /// version and grandmaster are always `stream`'s.
    legs: Option<Duplicates>,
    /// The SAP packet: its header, then the SDP.
    live: Box<[u8]>,
    spare: Box<[u8]>,
    /// How much of `live` is the packet.
    len: usize,
    hash: u16,
    /// The hashes of the process's open streams, which this one's is kept
    /// apart from once it is given them ([`Announcement::share`]).
    hashes: Option<&'static Hashes>,
    /// How many new descriptions did not fit, and were not announced.
    overflows: u64,
    /// The clock (and whether traceable) whose description did not fit,
    /// so that it is not tried (and counted, and a version taken) again
    /// on every packet.
    refused: Option<(RefClock, bool)>,
    /// The PTP domain a grandmaster is named in.
    domain: u8,
    /// Whether the description says the stream's time is traceable too,
    /// on a second `ts-refclk` line ([`StreamInfo::write_sdp_traceable`]).
    traceable: bool,
    /// The `a=fmtp` parameters, written into every description.
    parameters: FormatParameters,
    /// The mark of a stream passed on, written into every description.
    passed_on: Option<PassedOn>,
    /// The keywords and channel names, written into every description.
    words: OwnedWords,
}

/// A description's keywords and channel names ([`Words`]), owned.
#[derive(Clone, Debug, Default)]
struct OwnedWords {
    keywords: Option<String>,
    channel_names: Vec<String>,
}

impl OwnedWords {
    fn as_words(&self) -> Words<'_> {
        let mut words = Words::default();
        words.keywords = self.keywords.as_deref();
        words.channel_names = &self.channel_names;
        words
    }
}

/// Takes the time to live off each `c=` line of the description in
/// `sdp[..len]` whose address is not multicast: RFC 4566 clause 5.7 gives
/// a TTL to IPv4 multicast addresses only, and `StreamInfo::write_sdp`
/// writes one always. Gives the new length. No allocation; a multicast
/// description is left byte for byte as it was.
fn drop_unicast_ttl(sdp: &mut [u8], mut len: usize) -> usize {
    const PREFIX: &[u8] = b"c=IN IP4 ";
    let mut start = 0;
    while start < len {
        let end = sdp[start..len]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(len, |at| start + at + 1);
        let line = &sdp[start..end];
        if let Some(rest) = line.strip_prefix(PREFIX) {
            if let Some(slash) = rest.iter().position(|&b| b == b'/') {
                let address = std::str::from_utf8(&rest[..slash])
                    .ok()
                    .and_then(|text| text.parse::<Ipv4Addr>().ok());
                if address.is_some_and(|address| !address.is_multicast()) {
                    // From the slash to the end of the line's text.
                    let from = start + PREFIX.len() + slash;
                    let to = start + line.iter().position(|&b| b == b'\r').unwrap_or(line.len());
                    sdp.copy_within(to..len, from);
                    len -= to - from;
                    start = from;
                    continue;
                }
            }
        }
        start = end;
    }
    len
}

/// Whether a stream is timed by PTP, named by its grandmaster.
fn is_ptp(clock: &RefClock) -> bool {
    matches!(clock, RefClock::Ptp { .. })
}

/// Whether a stream timed by a grandmaster of `quality` is to be described
/// as traceable too: [`GrandmasterQuality::signals_traceable`], unless
/// only the grandmaster is to be named.
fn describe_traceable(quality: Option<GrandmasterQuality>, name_grandmaster: bool) -> bool {
    !name_grandmaster && quality.is_some_and(|q| q.signals_traceable())
}

/// `stream` as the largest description it can come to have: the longest
/// version number, and a PTP grandmaster in place of any other named
/// clock's text.
fn largest(stream: &mut StreamInfo) {
    stream.session_version = u64::MAX;
    if let RefClock::Ptp { .. } = stream.ref_clock {
        stream.ref_clock = RefClock::Ptp {
            grandmaster: ClockIdentity([0xff; 8]),
            domain: u8::MAX,
        };
    }
}

/// The room the largest description of a stream can come to take (see
/// [`largest`]), with its legs, parameters, mark and words, SAP header
/// left out.
fn room(
    stream: &StreamInfo,
    legs: Option<&Duplicates>,
    parameters: &FormatParameters,
    passed_on: Option<&PassedOn>,
    words: &OwnedWords,
) -> usize {
    let mut length = Length(0);
    match legs {
        Some(legs) => {
            let (mids, mut streams) = legs.clone().into_parts();
            streams.iter_mut().for_each(largest);
            let biggest = Duplicates::new(mids, streams).expect("the same legs, larger");
            let _ = biggest.write_sdp_described(&mut length, parameters, true, &words.as_words());
        }
        None => {
            let mut biggest = stream.clone();
            largest(&mut biggest);
            let _ = biggest.write_sdp_described(&mut length, parameters, true, &words.as_words());
        }
    }
    length.0 + passed_on.map_or(0, PassedOn::line_len)
}

impl Announcement {
    /// An announcement with room for the largest description the stream
    /// can come to have: the longest version number, and a PTP
    /// grandmaster in place of any other named clock's text.
    #[cfg(test)]
    fn new(interface: Ipv4Addr, stream: StreamInfo) -> Announcement {
        Announcement::described(interface, stream, None, FormatParameters::default(), None)
    }

    /// As [`Announcement::new`], for a stream sent on the legs given,
    /// described together; `stream` is the first leg's.
    #[cfg(test)]
    fn duplicated(interface: Ipv4Addr, stream: StreamInfo, legs: Duplicates) -> Announcement {
        Announcement::described(
            interface,
            stream,
            Some(legs),
            FormatParameters::default(),
            None,
        )
    }

    /// As [`Announcement::new`], for a stream sent on the legs given
    /// (`stream` the first leg's, described together) or once, with the
    /// `a=fmtp` parameters and the mark given.
    #[cfg(test)]
    fn described(
        interface: Ipv4Addr,
        stream: StreamInfo,
        legs: Option<Duplicates>,
        parameters: FormatParameters,
        passed_on: Option<PassedOn>,
    ) -> Announcement {
        Announcement::described_words(
            interface,
            stream,
            legs,
            parameters,
            passed_on,
            OwnedWords::default(),
        )
    }

    /// As [`Announcement::described`], with the keywords and channel names.
    fn described_words(
        interface: Ipv4Addr,
        stream: StreamInfo,
        legs: Option<Duplicates>,
        parameters: FormatParameters,
        passed_on: Option<PassedOn>,
        words: OwnedWords,
    ) -> Announcement {
        let capacity = room(
            &stream,
            legs.as_ref(),
            &parameters,
            passed_on.as_ref(),
            &words,
        );
        Announcement::make(
            interface, stream, legs, parameters, passed_on, words, capacity,
        )
        .expect("the description fits the largest it can come to be")
    }

    /// `None` if the description does not fit `capacity` bytes.
    #[cfg(test)]
    fn with_capacity(
        interface: Ipv4Addr,
        stream: StreamInfo,
        capacity: usize,
    ) -> Option<Announcement> {
        Announcement::make(
            interface,
            stream,
            None,
            FormatParameters::default(),
            None,
            OwnedWords::default(),
            capacity,
        )
    }

    fn make(
        interface: Ipv4Addr,
        stream: StreamInfo,
        legs: Option<Duplicates>,
        parameters: FormatParameters,
        passed_on: Option<PassedOn>,
        words: OwnedWords,
        capacity: usize,
    ) -> Option<Announcement> {
        let size = sap::HEADER_LEN + capacity;
        let domain = match stream.ref_clock {
            RefClock::Ptp { domain, .. } => domain,
            _ => 0,
        };
        let mut announcement = Announcement {
            interface,
            stream,
            legs,
            live: vec![0; size].into_boxed_slice(),
            spare: vec![0; size].into_boxed_slice(),
            len: 0,
            hash: 0,
            hashes: None,
            overflows: 0,
            refused: None,
            domain,
            traceable: false,
            parameters,
            passed_on,
            words,
        };
        announcement.render().then_some(announcement)
    }

    /// Writes the stream's description into the spare buffer, and makes it
    /// the announcement if it fitted. No allocation.
    fn render(&mut self) -> bool {
        let mut writer = Bounded {
            buf: &mut self.spare[sap::HEADER_LEN..],
            len: 0,
        };
        let words = self.words.as_words();
        let written = match &self.legs {
            Some(legs) => {
                legs.write_sdp_described(&mut writer, &self.parameters, self.traceable, &words)
            }
            None => self.stream.write_sdp_described(
                &mut writer,
                &self.parameters,
                self.traceable,
                &words,
            ),
        };
        let written = written.and_then(|()| match &self.passed_on {
            Some(mark) => mark.write(&mut writer),
            None => Ok(()),
        });
        if written.is_err() {
            return false;
        }
        let written_len = writer.len;
        let length = drop_unicast_ttl(&mut self.spare[sap::HEADER_LEN..], written_len);
        let mut hash = sap::id_hash_of_bytes(&self.spare[sap::HEADER_LEN..][..length]);
        if let Some(hashes) = self.hashes {
            // Before the old one is let go: a new version has another hash
            // (RFC 2974 section 6).
            hash = hashes.take(hash);
            hashes.let_go(self.hash);
        }
        sap::write_header(&mut self.spare, false, hash, self.interface);
        std::mem::swap(&mut self.live, &mut self.spare);
        (self.len, self.hash) = (sap::HEADER_LEN + length, hash);
        true
    }

    /// Keeps the announcement's hash, now and at each new version, apart
    /// from those of the other streams that share `hashes`. Once, before it
    /// is first announced.
    fn share(&mut self, hashes: &'static Hashes) {
        self.hash = hashes.take(self.hash);
        self.hashes = Some(hashes);
        sap::write_header(&mut self.live, false, self.hash, self.interface);
    }

    /// Gives every leg the stream's session version and PTP clock (its
    /// grandmaster). No allocation: the legs are taken
    /// apart and put back together, and nothing they are checked for
    /// changes.
    fn copy_to_legs(&mut self) {
        let Some(legs) = self.legs.take() else {
            return;
        };
        let (mids, mut streams) = legs.into_parts();
        for leg in &mut streams {
            leg.session_version = self.stream.session_version;
            if is_ptp(&leg.ref_clock) && is_ptp(&self.stream.ref_clock) {
                // A `Ptp`: no allocation to clone.
                leg.ref_clock = self.stream.ref_clock.clone();
            }
        }
        self.legs = Duplicates::new(mids, streams).ok();
        debug_assert!(self.legs.is_some(), "the legs stay one duplicated stream");
    }

    /// Records that the stream's clock now comes from `grandmaster`, as a
    /// new version of the description. False if that changed nothing, or
    /// the new description did not fit (the old one is kept, and counted).
    #[cfg(test)]
    fn follow_grandmaster(&mut self, grandmaster: ClockIdentity, record: &AtomicU64) -> bool {
        self.follow_clock(grandmaster, false, record)
    }

    /// Records the stream's PTP clock as the service now has it: named by
    /// `grandmaster` (in the stream's domain), and, when `traceable`,
    /// described as traceable time too (SMPTE ST 2110-10 clause 8.2), on a
    /// second line. A change of either is a new version of the
    /// description. False if that changed nothing, the stream is not
    /// timed by PTP, or the new description did not fit (the old one is
    /// kept, and counted). No allocation.
    fn follow_clock(
        &mut self,
        grandmaster: ClockIdentity,
        traceable: bool,
        record: &AtomicU64,
    ) -> bool {
        if !is_ptp(&self.stream.ref_clock) {
            return false;
        }
        let wanted = RefClock::Ptp {
            grandmaster,
            domain: self.domain,
        };
        if (self.stream.ref_clock == wanted && self.traceable == traceable)
            || self.refused.as_ref() == Some(&(wanted.clone(), traceable))
        {
            return false;
        }
        let version = self.stream.session_version;
        let before = std::mem::replace(&mut self.stream.ref_clock, wanted.clone());
        let was_traceable = std::mem::replace(&mut self.traceable, traceable);
        self.stream.session_version = raise(record, version);
        self.copy_to_legs();
        if self.render() {
            self.refused = None;
            return true;
        }
        self.refused = Some((wanted, traceable));
        // Back to what is announced (the version taken is left unused).
        self.stream.ref_clock = before;
        self.traceable = was_traceable;
        self.stream.session_version = version;
        self.copy_to_legs();
        self.overflows += 1;
        false
    }

    /// Describes the stream as traceable from the start, before it is
    /// first announced: the same version, as nothing was announced yet.
    /// The room made is for the largest description with the traceable
    /// line, so it fits.
    fn traceable_from_the_start(&mut self) {
        if !is_ptp(&self.stream.ref_clock) {
            return;
        }
        self.traceable = true;
        let fitted = self.render();
        debug_assert!(fitted, "a traceable description fits");
    }

    /// Gives the stream a new session name and new channel names, as a new
    /// version of its description, on every leg; the room is made larger
    /// first where the new one needs more (this allocates). The words are
    /// checked by the caller. False, and the old description kept, if it
    /// did not fit even so (never, as the room is made for it).
    fn describe(&mut self, name: String, channel_names: Vec<String>, record: &AtomicU64) -> bool {
        let version = self.stream.session_version;
        let old_name = std::mem::replace(&mut self.stream.name, name);
        let old_names = std::mem::replace(&mut self.words.channel_names, channel_names);
        self.stream.session_version = raise(record, version);
        self.name_legs();
        self.copy_to_legs();
        let size = sap::HEADER_LEN
            + room(
                &self.stream,
                self.legs.as_ref(),
                &self.parameters,
                self.passed_on.as_ref(),
                &self.words,
            );
        if size > self.spare.len() {
            self.spare = vec![0; size].into_boxed_slice();
        }
        let fitted = self.render();
        if self.spare.len() < self.live.len() {
            self.spare = vec![0; self.live.len()].into_boxed_slice();
        }
        if fitted {
            self.refused = None;
            return true;
        }
        debug_assert!(fitted, "the room is made for the new description");
        self.stream.name = old_name;
        self.words.channel_names = old_names;
        self.stream.session_version = version;
        self.name_legs();
        self.copy_to_legs();
        self.overflows += 1;
        false
    }

    /// Gives every leg the stream's session name.
    fn name_legs(&mut self) {
        let Some(legs) = self.legs.take() else {
            return;
        };
        let (mids, mut streams) = legs.into_parts();
        for leg in &mut streams {
            leg.name.clone_from(&self.stream.name);
        }
        self.legs = Duplicates::new(mids, streams).ok();
        debug_assert!(self.legs.is_some(), "the legs stay one duplicated stream");
    }

    fn packet(&self) -> &[u8] {
        &self.live[..self.len]
    }

    /// The packet as a withdrawal, for the caller to send; it is an
    /// announcement again once the closure returns.
    fn withdrawal(&mut self, send: impl FnOnce(&[u8])) {
        sap::set_deletion(&mut self.live[..self.len], true);
        send(&self.live[..self.len]);
        sap::set_deletion(&mut self.live[..self.len], false);
    }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        if let Some(hashes) = self.hashes {
            hashes.let_go(self.hash);
        }
    }
}

/// The message id hashes in use by a process's announcements, one bit each:
/// RFC 2974 section 6 asks for another one for each session of an
/// announcer, and 16 bits of a hash of the text meet now and then (in 34 of
/// 400 simulated hosts with 100 streams each). A listener that knows a
/// session by its hash alone never lists the second of such a pair.
///
/// Wait-free, allocating nothing: a stream takes one as it sends, when its
/// grandmaster changes. Another process's streams are not known here.
struct Hashes([AtomicU64; 1024]);

/// Those of this process.
static HASHES: Hashes = Hashes::new();

impl Hashes {
    const fn new() -> Hashes {
        Hashes([const { AtomicU64::new(0) }; 1024])
    }

    /// Takes `hash`, or the next one free after it; never 0. If none is
    /// free, `hash`.
    fn take(&self, hash: u16) -> u16 {
        (0..=u16::MAX)
            .map(|n| hash.wrapping_add(n))
            .filter(|&hash| hash != 0)
            .find(|&hash| {
                let bit = 1 << (hash % 64);
                self.0[usize::from(hash / 64)].fetch_or(bit, Ordering::Relaxed) & bit == 0
            })
            .unwrap_or(hash)
    }

    fn let_go(&self, hash: u16) {
        self.0[usize::from(hash / 64)].fetch_and(!(1 << (hash % 64)), Ordering::Relaxed);
    }
}

/// Sends in a row that must fail as from a gone interface before the
/// interface is taken to be away: 2, so that one `ENETUNREACH` or
/// `EHOSTUNREACH` from a routing blip does not hold the stream and start
/// its announcements again.
const GONE_SENDS_FOR_AWAY: u32 = 2;

/// The time to live of a session's packets, and whether they go whole.
#[derive(Clone, Copy)]
struct Ttl {
    multicast: u32,
    /// `None` for the system's own.
    unicast: Option<u32>,
    /// Whether the stream's packets are never sent in fragments
    /// ([`SendConfig::fragments`] off).
    whole: bool,
}

/// Opens a session's two sockets on `interface`: the announcements' and
/// the stream's, each bound to the address, sending multicast out of it
/// ([`net::open_sender`]: the interface, the time to live `ttl`, looped
/// back), the stream's marked as media; both non-blocking if `nonblocking`
/// (a stream sent on two legs, so that one leg's full send queue never
/// holds up the other). The one way they are opened, when the session
/// opens and again after the interface was away, so the two cannot
/// differ.
fn open_sockets(
    interface: Ipv4Addr,
    ttl: Ttl,
    nonblocking: bool,
) -> io::Result<(UdpSocket, UdpSocket, Option<String>)> {
    if crate::link::away_for_test(interface) {
        return Err(io::Error::from_raw_os_error(
            crate::link::ADDRESS_NOT_AVAILABLE,
        ));
    }
    let (sap_socket, _) = net::open_sender_reporting(interface, ttl.multicast, 0)?;
    let (socket, warning) = net::open_sender_reporting(interface, ttl.multicast, net::DSCP_MEDIA)?;
    if let Some(ttl) = ttl.unicast {
        socket.set_ttl(ttl)?;
    }
    for socket in [&sap_socket, &socket] {
        let set = net::by_the_interfaces_mtu(socket, ttl.whole);
        // A system too old for it sends as it did.
        if ttl.whole {
            set?;
        }
    }
    if nonblocking {
        sap_socket.set_nonblocking(true)?;
        socket.set_nonblocking(true)?;
    }
    Ok((sap_socket, socket, warning))
}

/// Holds a socket sending to the unicast address `to` to the interface
/// that has `interface`, so that each leg of a stream sent twice leaves by
/// its own interface whatever the routes say (a socket bound to an
/// address fixes the packets' source address, not the interface they
/// leave by). Multicast leaves by the interface set on the socket
/// already. `None` when held or multicast; otherwise why not, in words.
fn hold_to_interface(socket: &UdpSocket, interface: Ipv4Addr, to: Ipv4Addr) -> Option<String> {
    if to.is_multicast() {
        return None;
    }
    let why = match net::interface_index(interface) {
        Some(index) => net::hold_unicast_to_interface(socket, index)
            .err()?
            .to_string(),
        None => "no interface has the address".to_string(),
    };
    Some(format!(
        "datagrams from {interface} to {to} are not held to that address's interface ({why}): \
         they leave by whichever interface the system's route to {to} takes"
    ))
}

/// A warning when the system routes the two unicast destinations `first`
/// and `second` by one interface: each leg is held to its own (see
/// `hold_to_interface`), but the routes say the networks are not apart,
/// so the path separation two legs are for may not be there.
fn same_route_warning(first: Ipv4Addr, second: Ipv4Addr) -> Option<String> {
    let index = |to| net::route_source(to).and_then(net::interface_index);
    let (a, b) = (index(first)?, index(second)?);
    (a == b).then(|| {
        format!(
            "the system routes both legs' destinations ({first} and {second}) by one \
             interface: each leg is held to its own interface, but check that the two \
             networks are really apart"
        )
    })
}

/// A warning when a stream's destination is a public address: it is then
/// neither encrypted nor repaired on the way.
fn public_warning(to: Ipv4Addr) -> Option<String> {
    let public = !to.is_multicast() && anyway_link_core::address::check(to.into()).is_err();
    public.then(|| {
        format!(
            "{to} is a public address: the stream goes there unencrypted, and what the way \
             loses is not repaired. Anyone on the way can listen in. Use a VPN (Tailscale, \
             WireGuard) and `anyway link`, or an SRT or RIST gateway with encryption: see \
             docs/linking-sites.md"
        )
    })
}

/// The error a send from an interface that is gone gives, for a test.
#[cfg(unix)]
const NETWORK_DOWN: i32 = libc::ENETDOWN;
#[cfg(not(unix))]
const NETWORK_DOWN: i32 = 10050; // WSAENETDOWN

/// What a session shares with its legs when one opens its sockets again.
struct Reopening<'a> {
    ttl: Ttl,
    /// Tries at opening again still to fail, for a test.
    fail_for_test: &'a mut u32,
    /// The session's DSCP warning, if any yet.
    dscp_warning: &'a mut Option<String>,
}

/// One leg a stream is sent on: its sockets, where it sends, and the
/// state of its interface. A stream sent once has one; one sent twice
/// (SMPTE ST 2022-7) two, each going away, reopening and coming back on
/// its own.
struct LegOut {
    /// The address it sends from.
    interface: Ipv4Addr,
    socket: UdpSocket,
    to: SocketAddrV4,
    sap_socket: UdpSocket,
    /// Whether its sockets are non-blocking (a stream sent on two legs).
    nonblocking: bool,
    /// Packets sent on it, and packets that failed on it (away or not).
    sent: u64,
    failed: u64,
    /// Whether the interface is away (its sends fail as from an interface
    /// that is gone: see [`crate::link::is_gone`]), the packets not sent
    /// meanwhile, and the times it went.
    away: bool,
    away_packets: u64,
    away_times: u64,
    /// Sends in a row that failed as from a gone interface.
    gone_in_a_row: u32,
    /// When the sends began failing (whatever the error), while they
    /// fail.
    failing_since: Option<i64>,
    /// While away: when the address is looked for next, and when it was
    /// found back (the old sockets then have a second to work).
    next_look_ns: i64,
    back_seen: Option<i64>,
    /// When the sockets are opened again next, once that has been tried.
    retry: crate::link::Retry,
    /// Tries at opening the sockets again, those that failed, and why the
    /// last failed while none has worked since.
    reopen_attempts: u64,
    reopen_failures: u64,
    reopen_error: Option<(io::ErrorKind, Option<i32>)>,
    /// The count of aways when its sockets were opened (see
    /// [`SendSession::keep_sockets_broken_after_away_for_test`]).
    sockets_generation: u64,
    /// Sends still to fail for a test, and the system error they fail
    /// with (see [`SendSession::fail_next_sends_on_leg_for_tests`]).
    fail_sends_for_test: u32,
    fail_error_for_test: i32,
    /// Sends still to drop silently for a test, as a network that loses
    /// them (see [`SendSession::drop_next_packets_on_leg_for_tests`]).
    drop_sends_for_test: u32,
    /// Watches the receiver of a unicast leg, and the packets not sent
    /// while it is gone.
    watch: Option<Watcher>,
    /// Reports to the group of a multicast leg, when asked for.
    reports: Option<GroupReporter>,
    stopped_packets: u64,
}

/// What became of one packet on one leg.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// It was sent; `back`: the leg was away until now.
    Sent {
        back: bool,
    },
    Failed,
}

impl LegOut {
    fn open(
        interface: Ipv4Addr,
        to: SocketAddrV4,
        ttl: Ttl,
        nonblocking: bool,
    ) -> io::Result<(LegOut, Option<String>, Option<String>)> {
        let (sap_socket, socket, warning) = open_sockets(interface, ttl, nonblocking)?;
        let held = hold_to_interface(&socket, interface, *to.ip());
        let leg = LegOut {
            interface,
            socket,
            to,
            sap_socket,
            nonblocking,
            sent: 0,
            failed: 0,
            away: false,
            away_packets: 0,
            away_times: 0,
            gone_in_a_row: 0,
            failing_since: None,
            next_look_ns: 0,
            back_seen: None,
            retry: crate::link::Retry::new(),
            reopen_attempts: 0,
            reopen_failures: 0,
            reopen_error: None,
            sockets_generation: crate::link::away_generation(),
            fail_sends_for_test: 0,
            fail_error_for_test: NETWORK_DOWN,
            drop_sends_for_test: 0,
            watch: None,
            reports: None,
            stopped_packets: 0,
        };
        Ok((leg, warning, held))
    }

    /// Hands `packet` to the network. Windows may give a send the refusal
    /// of an earlier packet (WSAECONNRESET: its documentation has it; none
    /// did when tried): this one did not leave then, and is sent again, once.
    /// No other system gives a socket that is not connected such an error.
    fn send(&mut self, packet: &[u8], fail: bool, stale: bool) -> io::Result<usize> {
        match self.send_once(packet, fail, stale) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {
                self.send_once(packet, fail, stale)
            }
            result => result,
        }
    }

    /// One `sendto`, or a failure a test
    /// asked for (`fail`, or this leg's own, or its address taken away;
    /// `stale`: sockets opened before an away stay broken).
    fn send_once(&mut self, packet: &[u8], fail: bool, stale: bool) -> io::Result<usize> {
        let fail_here = self.fail_sends_for_test > 0;
        self.fail_sends_for_test = self.fail_sends_for_test.saturating_sub(1);
        let drop_here = !fail_here && self.drop_sends_for_test > 0;
        self.drop_sends_for_test = self
            .drop_sends_for_test
            .saturating_sub(u32::from(drop_here));
        if drop_here {
            // Lost on the way: the send "worked", as a network's loss does.
            Ok(packet.len())
        } else if fail_here {
            Err(io::Error::from_raw_os_error(self.fail_error_for_test))
        } else if crate::link::away_for_test(self.interface) || fail {
            Err(io::Error::from_raw_os_error(NETWORK_DOWN))
        } else if stale && self.sockets_generation != crate::link::away_generation() {
            Err(io::Error::from_raw_os_error(
                crate::link::ADDRESS_NOT_AVAILABLE,
            ))
        } else {
            self.socket.send_to(packet, self.to)
        }
    }

    /// Counts what a send did, and runs the leg's away and reopen states
    /// on it (at local time `now`).
    fn settle(
        &mut self,
        result: io::Result<usize>,
        now: i64,
        reopening: &mut Reopening<'_>,
    ) -> Outcome {
        match result {
            Ok(_) => {
                self.sent += 1;
                self.gone_in_a_row = 0;
                if self.failing_since.is_some() {
                    self.failing_since = None;
                    self.retry.reset();
                    self.next_look_ns = 0;
                    self.back_seen = None;
                }
                let back = self.away;
                self.away = false;
                Outcome::Sent { back }
            }
            Err(error) => {
                self.failed += 1;
                if crate::link::is_gone(&error) {
                    self.gone_in_a_row = self.gone_in_a_row.saturating_add(1);
                    if self.away {
                        self.away_packets += 1;
                    } else if self.gone_in_a_row >= GONE_SENDS_FOR_AWAY {
                        // Confirmed: the packets that failed in the run
                        // count as not sent while away.
                        self.away = true;
                        self.away_times += 1;
                        self.away_packets += u64::from(self.gone_in_a_row);
                    }
                    self.recover(now, reopening);
                } else {
                    // Not the interface (EPERM, EMSGSIZE, ENOBUFS, a full
                    // queue on a non-blocking socket...): no reopen for
                    // it, and the run of gone sends is over.
                    self.gone_in_a_row = 0;
                    self.failing_since = None;
                }
                Outcome::Failed
            }
        }
    }

    /// After a send that failed as gone at local time `now`: opens the sockets
    /// again if that is due (see [`SendSession::reopen_attempts`]).
    fn recover(&mut self, now: i64, reopening: &mut Reopening<'_>) {
        let since = *self.failing_since.get_or_insert(now);
        let due = if self.retry.waiting() {
            self.retry.due(now)
        } else if self.away {
            if let Some(seen) = self.back_seen {
                // A fallback only: the old sockets usually work again by
                // themselves (seen on a Mac); a second of sends on them
                // first.
                now - seen >= self.retry.scaled(crate::link::CHECK_NS)
            } else {
                // Is it back? Looked at once a second at most, by a bind.
                if now < self.next_look_ns {
                    return;
                }
                self.next_look_ns = now + self.retry.scaled(crate::link::CHECK_NS);
                if crate::link::address_assigned(self.interface) {
                    self.back_seen = Some(now);
                }
                false
            }
        } else {
            now - since >= self.retry.scaled(crate::link::CHECK_NS)
        };
        if due {
            self.reopen(now, reopening);
        }
    }

    /// Opens the sockets again, as they were opened ([`open_sockets`]).
    /// Whether or not it works, the next try waits (sends that still fail
    /// after a reopen that worked try again later, too).
    fn reopen(&mut self, now: i64, reopening: &mut Reopening<'_>) {
        self.reopen_attempts += 1;
        self.retry.tried(now);
        let opened = if *reopening.fail_for_test > 0 {
            *reopening.fail_for_test -= 1;
            Err(io::Error::from_raw_os_error(
                crate::link::ADDRESS_NOT_AVAILABLE,
            ))
        } else {
            open_sockets(self.interface, reopening.ttl, self.nonblocking)
        };
        match opened {
            Ok((sap_socket, socket, warning)) => {
                *reopening.dscp_warning = reopening.dscp_warning.take().or(warning);
                // Said at open, if it failed then; it would fail alike now.
                let _ = hold_to_interface(&socket, self.interface, *self.to.ip());
                // The old ones are closed here.
                self.sap_socket = sap_socket;
                self.socket = socket;
                if let Some(watch) = &self.watch {
                    watch.sends_from(&self.socket);
                }
                self.reopen_error = None;
                self.sockets_generation = crate::link::away_generation();
            }
            Err(error) => {
                self.reopen_failures += 1;
                self.reopen_error = Some((error.kind(), error.raw_os_error()));
            }
        }
    }
}

/// One stream being sent. Its announcement is withdrawn when it is
/// dropped.
pub struct SendSession {
    announcement: Announcement,
    /// The newest version of this session announced in this process.
    announced_version: Arc<AtomicU64>,
    sap_to: SocketAddrV4,
    /// Whether it is announced over SAP: every leg's destination is a
    /// multicast group. A stream to a unicast address is not (its
    /// description is [`SendSession::description`]).
    announce: bool,
    /// Where it is sent, for this process's other streams to know.
    _in_use: Vec<InUse>,
    /// The legs it is sent on: one, or two (SMPTE ST 2022-7), the first
    /// the primary.
    legs: Vec<LegOut>,
    /// The time to live its sockets are opened with, again too.
    ttl: Ttl,
    packetizer: Packetizer,
    /// Whether its packets are numbered from the media clock
    /// ([`SendConfig::numbered`]).
    numbered: bool,
    media: MediaClock,
    ptp: Option<Arc<PtpService>>,
    /// [`SendConfig::name_grandmaster`].
    name_grandmaster: bool,
    /// Whether the grandmaster followed was last read as traceable
    /// ([`describe_traceable`]): kept for a packet whose read of it found
    /// it being written.
    traceable: bool,
    model: ClockModel,
    /// The first frame of the next packet, once the first has been timed.
    frame: Option<i64>,
    next_sap: i64,
    announcements: usize,
    /// Packets that left on at least one leg.
    sent: u64,
    /// F32 samples written as zero ([`SendCounts`]).
    non_finite: u64,
    subnormal: u64,
    /// Packets their source left out.
    left_out: u64,
    /// Where [`SendCounts`] are published, once a packet time.
    counts: Arc<Snapshot<SEND_COUNT_WORDS>>,
    samples: Vec<f32>,
    packet: Vec<u8>,
    /// Frames in a packet, and one packet's time in nanoseconds (which a
    /// call that holds waits).
    frames: i64,
    packet_ns: i64,
    withdrawn: bool,
    /// Its place in the record of sleeps its clock service reads (the
    /// process's), so the two agree on whether the machine slept.
    sleeps: SleepCursor,
    /// Waits until a local time: [`net::sleep_until`], but in tests.
    wait: fn(i64),
    /// How late a packet may leave ([`latest_ns`]).
    latest_ns: i64,
    /// What to do about it.
    gate: ResumeGate,
    /// The announcement intervals are divided by this:
    /// 1 but in tests (see [SendSession::set_time_scale_for_tests]).
    time_scale: i64,
    announced: u64,
    /// See [`SendSession::stalled_packets`].
    stalled_packets: u64,
    /// See [`SendSession::stalls`].
    stalls: u64,
    /// See [`SendSession::warnings`].
    warnings: Vec<String>,
    /// See [`SendSession::dscp_warning`].
    dscp_warning: Option<String>,
    /// Tries at opening again still to fail, for a test.
    fail_reopens_for_test: u32,
    /// Sends still to fail as from a gone interface on the first leg, for
    /// a unit test.
    #[cfg(test)]
    fail_for_tests: u32,
    /// Packets still to be dropped for a test (see
    /// [`SendSession::drop_next_packet_for_tests`]).
    #[cfg(feature = "test-hooks")]
    drop_for_tests: u32,
    /// For a test: whether sockets opened before the interface was last
    /// taken away by [`crate::link::set_away_for_test`] stay broken until
    /// reopened.
    stale_for_test: bool,
}

/// Refuses a destination a stream may not be sent to from `interface`,
/// as [`SendSession::open`] does before it opens anything: the check a
/// host can make earlier, when a destination is typed in.
///
/// Allowed: a multicast group, and a unicast address (ST 2110-10 clause
/// 6.5 allows both). Refused:
///
/// * [`SendError::NotMulticast`] for an address that is neither: 0.0.0.0/8,
///   240.0.0.0/4 (the limited broadcast address 255.255.255.255 among
///   them), and the subnet broadcast address of the subnet `interface`
///   has, if the system has an interface with that address;
/// * [`SendError::ControlBlock`] for a group in 224.0.0.0/24 or
///   224.0.1.0/24, the multicast control blocks.
///
/// It reads the system's interface list for the broadcast check and opens
/// no socket, sends nothing. It does not refuse a group the network keeps
/// for a protocol outside those blocks, such as SAP's 239.255.255.255: see
/// [`kept_group`] for those. The result for an address is the same
/// each call unless the interface's address or netmask changes.
///
/// # Examples
///
/// The example leaves out the subnet broadcast address (127.255.255.255
/// for the loopback interface): it is refused only on a system that lists
/// an interface with the address given, which a test cannot rely on.
///
/// ```
/// use std::net::Ipv4Addr;
/// use anyway_stream::send_session::{check_destination, SendError};
///
/// let interface = Ipv4Addr::LOCALHOST;
/// // An administratively scoped group, and a unicast address.
/// assert!(check_destination(Ipv4Addr::new(239, 69, 1, 1), interface).is_ok());
/// assert!(check_destination(Ipv4Addr::new(192, 0, 2, 7), interface).is_ok());
/// // The local network control block.
/// assert!(matches!(
///     check_destination(Ipv4Addr::new(224, 0, 0, 251), interface),
///     Err(SendError::ControlBlock(_))
/// ));
/// // Not a destination at all.
/// assert!(matches!(
///     check_destination(Ipv4Addr::BROADCAST, interface),
///     Err(SendError::NotMulticast(_))
/// ));
/// assert!(matches!(
///     check_destination(Ipv4Addr::UNSPECIFIED, interface),
///     Err(SendError::NotMulticast(_))
/// ));
/// ```
pub fn check_destination(destination: Ipv4Addr, interface: Ipv4Addr) -> Result<(), SendError> {
    if !destination.is_multicast() {
        if destination.octets()[0] == 0
            || destination.octets()[0] >= 240
            || net::subnet_broadcast(interface) == Some(destination)
        {
            return Err(SendError::NotMulticast(destination));
        }
        return Ok(());
    }
    if destination.octets()[..2] == [224, 0] && destination.octets()[2] <= 1 {
        return Err(SendError::ControlBlock(destination));
    }
    Ok(())
}

/// What a multicast group is kept for, if a send may not use it: the local
/// network's own protocols (224.0.0.0/24, PTP's peer delay group
/// 224.0.0.107 among them), PTP (224.0.1.129 to 224.0.1.132) and the
/// announcements (SAP: 239.255.255.255, and 224.2.127.254 of SAPv1). `None`
/// for any other address, a unicast one included.
///
/// The text names what the group is kept for, to be put in a message after
/// "which is kept for". It is a different check from [`check_destination`],
/// which refuses the control blocks (all of 224.0.1.0/24, where this names
/// only PTP's four groups) and what is no destination, while this also names
/// SAP's groups, which that does not. A host that lets a user pick a group
/// (a sound card's bridge, for one) uses both. [`SendSession::open`] uses only [`check_destination`]. It looks
/// at the address alone: no system call, no allocation.
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use anyway_stream::send_session::kept_group;
///
/// assert_eq!(kept_group(Ipv4Addr::new(224, 0, 1, 129)), Some("PTP"));
/// assert_eq!(
///     kept_group(Ipv4Addr::new(239, 255, 255, 255)),
///     Some("announcements (SAP)")
/// );
/// assert!(kept_group(Ipv4Addr::new(224, 0, 0, 251)).is_some());
/// // A group a stream may use.
/// assert_eq!(kept_group(Ipv4Addr::new(239, 69, 1, 1)), None);
/// ```
pub fn kept_group(group: Ipv4Addr) -> Option<&'static str> {
    let [a, b, c, d] = group.octets();
    match (a, b, c, d) {
        (224, 0, 0, _) => Some("the local network's own protocols (224.0.0.0/24)"),
        (224, 0, 1, 129..=132) => Some("PTP"),
        (239, 255, 255, 255) | (224, 2, 127, 254) => Some("announcements (SAP)"),
        _ => None,
    }
}

impl SendSession {
    /// Opens the stream and its announcement; nothing is sent until
    /// [SendSession::send_next] is called.
    ///
    /// With a PTP service the stream is timed by it, starting from the
    /// model given, and names its grandmaster. The service must be locked
    /// and follow the domain the stream asks for (see [check_clock]).
    /// Without one it free-runs on the model given.
    ///
    /// Opening a multicast stream starts no thread, unless
    /// [`SendConfig::multicast_reports`] asks for one a leg; a unicast one
    /// starts one for each leg, which watches its receiver ([`crate::keepalive`])
    /// and ends with the session. It reads the service's grandmaster once
    /// (see [SendSession::send_next] for how it follows it after).
    pub fn open(
        interface: Ipv4Addr,
        config: SendConfig,
        ptp: Option<Arc<PtpService>>,
        model: ClockModel,
    ) -> Result<SendSession, SendError> {
        check_format(
            config.sample_rate,
            config.encoding,
            config.channels,
            config.frames_per_packet,
        )?;
        let payload_type = config
            .payload_type
            .unwrap_or_else(|| config.encoding.default_payload_type());
        if !(96..=127).contains(&payload_type) {
            return Err(SendError::PayloadType(payload_type));
        }
        if let Some(order) = &config.format_parameters.channel_order {
            if order.channels() != u32::from(config.channels) {
                return Err(SendError::ChannelOrder {
                    declared: order.channels(),
                    channels: config.channels,
                });
            }
            if order.needs_am824() && config.encoding != Encoding::Am824 {
                return Err(SendError::Format(format!(
                    "the channel order {order} has the group AES3, which only an AM824 stream \
                     can have (SMPTE ST 2110-31 clause 6.2): this one is {}",
                    config.encoding.name()
                )));
            }
        }
        check_channel_names(&config.channel_names, config.channels)?;
        if let Some(keywords) = &config.keywords {
            check_keywords(keywords)?;
        }
        // The same session every run, so that a receiver takes a restart as
        // a new version of the stream it knows and not as another stream.
        // The version is the time, so each run's is higher than the last.
        let session_id = chosen_session_id(config.session_id, interface, &config.name)?;
        let ref_clock = match &ptp {
            Some(ptp) => {
                check_clock(ptp.clock().is_some(), config.domain, ptp.domain())?;
                RefClock::Ptp {
                    grandmaster: ptp.status().grandmaster().unwrap_or_default(),
                    domain: config.domain,
                }
            }
            None => RefClock::Local,
        };
        let name = config.name;
        let destination = config
            .destination
            .unwrap_or_else(|| default_group(interface, &name));
        check_destination(destination, interface)?;
        // The second leg's address, group and port.
        let secondary = match &config.secondary {
            Some(leg) => {
                let to = leg
                    .destination
                    .unwrap_or_else(|| default_group(leg.interface, &name));
                check_destination(to, leg.interface)?;
                if to.is_multicast() != destination.is_multicast() {
                    return Err(SendError::MixedLegs);
                }
                Some((leg.interface, to, leg.port.unwrap_or(config.port)))
            }
            None => None,
        };
        let origin = session_origin(config.origin, interface)?;
        let (session_version, announced_version) = next_version(
            origin,
            session_id,
            net::system_tai_ns() as u64 / 1_000_000_000,
        );
        let stream = StreamInfo {
            name,
            origin,
            session_id,
            session_version,
            destination,
            port: config.port,
            ttl: config.ttl.map_or(MULTICAST_TTL, |ttl| ttl.max(1)),
            payload_type,
            encoding: config.encoding,
            sample_rate: config.sample_rate,
            channels: config.channels,
            frames_per_packet: config.frames_per_packet,
            ref_clock,
            media_clock_offset: Some(0),
            // The source filter of ST 2110-10 clause 8.4 (RFC 4570): the
            // stream comes from the address it is sent from.
            source: Some(interface),
        };
        // Both legs described together (ST 2110-10 clause 8.5): one
        // session, the second leg's section its own group, port and
        // source. Checked before any socket is opened.
        let legs = match secondary {
            Some((from, to, port)) => {
                let mut second = stream.clone();
                (second.destination, second.port, second.source) = (to, port, Some(from));
                let mids = LEG_MIDS.iter().map(|mid| mid.to_string()).collect();
                Some(Duplicates::new(mids, vec![stream.clone(), second]).map_err(SendError::Legs)?)
            }
            None => None,
        };
        let ttl = Ttl {
            multicast: stream.ttl as u32,
            unicast: config.ttl.map(|ttl| u32::from(ttl.max(1))),
            whole: !config.fragments,
        };
        let two = secondary.is_some();
        let mut warnings = Vec::new();
        for from in [Some(interface), secondary.map(|(from, _, _)| from)]
            .into_iter()
            .flatten()
        {
            let Some(why) = too_large_for(from, &stream) else {
                continue;
            };
            if !config.fragments {
                return Err(SendError::TooLarge(why));
            }
            warnings.push(format!(
                "{why}. Until then each packet goes in fragments, which a receiver may ignore"
            ));
        }
        // Both legs are multicast or both unicast (refused otherwise,
        // above), so this is the first leg's.
        let announce = destination.is_multicast();
        let second = secondary.map(|(_, to, _)| to);
        warnings.extend(
            [Some(destination), second]
                .into_iter()
                .flatten()
                .filter_map(public_warning),
        );
        let (first, dscp_warning, held) = LegOut::open(
            interface,
            SocketAddrV4::new(destination, config.port),
            ttl,
            two,
        )?;
        warnings.extend(held);
        let mut legs_out = Vec::with_capacity(MAX_LEGS);
        legs_out.push(first);
        if let Some((from, to, port)) = secondary {
            let (second, _, held) = LegOut::open(from, SocketAddrV4::new(to, port), ttl, true)?;
            warnings.extend(held);
            legs_out.push(second);
            if !to.is_multicast() {
                warnings.extend(same_route_warning(destination, to));
            }
        }
        if !announce && config.keep_alive != KeepAlive::Off {
            for leg in &mut legs_out {
                let packet_ns = i64::from(config.frames_per_packet) * 1_000_000_000
                    / i64::from(config.sample_rate);
                let watch = Watcher::start(
                    leg.interface,
                    leg.to,
                    config.keep_alive,
                    config.reports,
                    config.sample_rate,
                    packet_ns,
                )?;
                watch.sends_from(&leg.socket);
                leg.watch = Some(watch);
            }
        }
        if announce && config.multicast_reports {
            for leg in &mut legs_out {
                leg.reports =
                    GroupReporter::start(leg.interface, leg.to, ttl.multicast, config.sample_rate)?;
            }
        }
        let mut in_use = Vec::with_capacity(MAX_LEGS);
        for (from, to, port) in [Some((interface, destination, config.port)), secondary]
            .into_iter()
            .flatten()
        {
            let (leg, said) = InUse::take(from, to, port, &stream);
            in_use.push(leg);
            warnings.extend(said);
        }
        let seed = local_now_ns() as u64 ^ stream.session_version;
        let mut packetizer = Packetizer::new(
            stream.payload_type,
            stream.encoding,
            config.channels as usize,
            config.numbered.unwrap_or(seed as u32),
            (seed >> 32) as u16,
        );
        if let Some(status) = ChannelStatus::professional_pcm(config.sample_rate) {
            // AM824 only: linear PCM at the stream's rate (AES3-2).
            packetizer = packetizer.with_channel_status(status);
        }
        let frames = i64::from(config.frames_per_packet);
        let packet_ns = frames * 1_000_000_000 / i64::from(config.sample_rate);
        let packet_bytes = RTP_HEADER_LEN
            + stream
                .encoding
                .payload_bytes(frames as usize * config.channels as usize);
        let sleeps = ptp
            .as_ref()
            .map_or_else(sleep::monitor, |ptp| ptp.sleep_monitor())
            .cursor();
        let mut announcement = Announcement::described_words(
            interface,
            stream,
            legs,
            config.format_parameters,
            config.passed_on,
            OwnedWords {
                keywords: config.keywords,
                channel_names: config.channel_names,
            },
        );
        let quality = ptp
            .as_ref()
            .and_then(|ptp| ptp.try_grandmaster_quality().flatten());
        let traceable = describe_traceable(quality, config.name_grandmaster);
        if traceable {
            announcement.traceable_from_the_start();
        }
        announcement.share(&HASHES);
        Ok(SendSession {
            announcement,
            announced_version,
            sap_to: SocketAddrV4::new(sap::MULTICAST, sap::PORT),
            announce,
            _in_use: in_use,
            legs: legs_out,
            ttl,
            packetizer,
            numbered: config.numbered.is_some(),
            media: MediaClock {
                sample_rate: config.sample_rate,
                offset: 0,
            },
            ptp,
            name_grandmaster: config.name_grandmaster,
            traceable,
            model,
            frame: None,
            next_sap: 0,
            announcements: 0,
            sent: 0,
            non_finite: 0,
            subnormal: 0,
            left_out: 0,
            counts: Arc::new(Snapshot::new([0; SEND_COUNT_WORDS])),
            samples: vec![0f32; frames as usize * config.channels as usize],
            packet: Vec::with_capacity(packet_bytes),
            frames,
            packet_ns,
            withdrawn: false,
            sleeps,
            wait: net::sleep_until,
            latest_ns: latest_ns(config.late_burst, frames, config.sample_rate),
            stalled_packets: 0,
            stalls: 0,
            warnings,
            gate: ResumeGate::default(),
            time_scale: 1,
            announced: 0,
            dscp_warning,
            fail_reopens_for_test: 0,
            #[cfg(test)]
            fail_for_tests: 0,
            #[cfg(feature = "test-hooks")]
            drop_for_tests: 0,
            stale_for_test: false,
        })
    }

    /// Describes the stream anew while it sends: `name` its session name
    /// (`s=`) and `channel_names` its channels' names (the media `i=` line,
    /// none: no such line), checked as [`SendSession::open`] checks
    /// [`SendConfig::name`] and [`SendConfig::channel_names`]. The new
    /// description is a new version of the same session (`o=` session
    /// version higher than any announced before, the same session id and
    /// origin), on every leg, announced with the next packet and in a burst
    /// after, as at a new grandmaster; the old one is not withdrawn, as a
    /// receiver takes the new version in its place. Nothing else changes:
    /// group, port, SSRC, payload type, keywords, and the RTP stream, whose
    /// sequence numbers and timestamps run on.
    ///
    /// True if it changed the description, false if it was so already (no
    /// new version). A refusal ([`SendError::ChannelNames`]) changes
    /// nothing. It allocates, unlike [`SendSession::send_next`]: call it
    /// between packets, on the thread that sends.
    pub fn describe(
        &mut self,
        name: impl Into<String>,
        channel_names: Vec<String>,
    ) -> Result<bool, SendError> {
        let name = name.into();
        check_channel_names(&channel_names, self.announcement.stream.channels)?;
        if name == self.announcement.stream.name
            && channel_names == self.announcement.words.channel_names
        {
            return Ok(false);
        }
        if !self
            .announcement
            .describe(name, channel_names, &self.announced_version)
        {
            return Ok(false);
        }
        self.announced_version
            .fetch_max(self.announcement.stream.session_version, Ordering::Relaxed);
        (self.next_sap, self.announcements) = (0, 0);
        Ok(true)
    }

    /// The stream as it is announced now.
    pub fn stream(&self) -> &StreamInfo {
        &self.announcement.stream
    }

    /// The `a=fmtp` parameters of its description
    /// ([`SendConfig::format_parameters`]), which [`SendSession::stream`]
    /// does not hold: [`SendSession::description`] has them.
    pub fn format_parameters(&self) -> &FormatParameters {
        &self.announcement.parameters
    }

    /// How many times a changed description did not fit the room made for
    /// it when the stream was opened, so that the old one stayed announced.
    /// The room is sized for the largest description the stream can come
    /// to have, so this is 0 unless something is wrong.
    pub fn announcement_overflows(&self) -> u64 {
        self.announcement.overflows
    }

    /// How many packets have been sent: on two legs, those that left on
    /// at least one ([`SendSession::leg_sent`] counts each leg's).
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// F32 streams: how many samples were NaN or ±infinity and were
    /// written as +0.0 ([`SendCounts::non_finite`]).
    pub fn non_finite(&self) -> u64 {
        self.non_finite
    }

    /// F32 streams: how many samples were subnormal and were written as
    /// 0.0 of the same sign ([`SendCounts::subnormal`]).
    pub fn subnormal(&self) -> u64 {
        self.subnormal
    }

    /// The counts as the getters give them now.
    pub fn counts(&self) -> SendCounts {
        SendCounts {
            packets: self.sent,
            non_finite: self.non_finite,
            subnormal: self.subnormal,
            copy_packets: 0,
            left_out: self.left_out,
        }
    }

    /// The stream's channels.
    fn width(&self) -> usize {
        self.samples.len() / (self.frames as usize).max(1)
    }

    /// Whether `source` can fill this stream: ask before sending from one
    /// made elsewhere. A source of another rate or with other channels
    /// ([`PacketSource::format`]) is refused, and [`SendSession::send_next`]
    /// would send silence in its place.
    pub fn accepts(&self, source: &dyn PacketSource) -> Result<(), SendError> {
        let (rate, channels) = (self.media.sample_rate, self.width());
        match source.format() {
            Some((r, c)) if !fits(source, rate, channels) => Err(SendError::Format(format!(
                "the source has {c} channels at {r} Hz, and the stream {channels} at {rate} Hz"
            ))),
            _ => Ok(()),
        }
    }

    /// A reader of this stream's [`SendCounts`] for other threads, published
    /// once a packet time by [`SendSession::send_next`]. Readers may be
    /// made and dropped at any time; the publication is the session's own.
    pub fn counts_reader(&self) -> SendCountsReader {
        SendCountsReader(self.counts.clone())
    }

    /// The stream's description (SDP) as it is announced, or would be: what
    /// a receiver needs to take the stream, for a host to give through
    /// another channel than SAP (ST 2110-10 clause 8.1), such as a file. It
    /// changes with each new version (a new grandmaster: see
    /// [`Sent::grandmaster_changed`]). For a multicast stream sent once it
    /// is what [`StreamInfo::to_sdp`] writes of [`SendSession::stream`],
    /// with [`SendConfig::passed_on`]'s line after it, if there is one;
    /// a stream to a unicast address has no time to live on its `c=` line,
    /// and one sent on two legs is [`SendSession::duplicates`]'s. No
    /// allocation.
    pub fn description(&self) -> &str {
        let announcement = &self.announcement;
        std::str::from_utf8(&announcement.live[sap::HEADER_LEN..announcement.len]).unwrap_or("")
    }

    /// The stream's legs as announced, when it is sent on two
    /// ([`SendConfig::secondary`]): one description with an
    /// `a=group:DUP` (ST 2110-10 clause 8.5), the first leg's section
    /// being [`SendSession::stream`]. `None` for a stream sent once.
    pub fn duplicates(&self) -> Option<&Duplicates> {
        self.announcement.legs.as_ref()
    }

    /// The legs the stream is sent on: 1, or 2 with
    /// [`SendConfig::secondary`]. Leg 0 is the first (primary), leg 1 the
    /// second.
    pub fn leg_count(&self) -> usize {
        self.legs.len()
    }

    /// What is known of the receiver of leg `leg` (0, or 1 for a second
    /// leg), to be read from any thread; `None` for a multicast leg, for
    /// [`KeepAlive::Off`], and for no such leg.
    pub fn keep_alive(&self, leg: usize) -> Option<KeepAliveReader> {
        Some(self.legs.get(leg)?.watch.as_ref()?.reader())
    }

    /// Packets not sent on leg `leg` because its receiver was gone.
    pub fn leg_stopped_packets(&self, leg: usize) -> u64 {
        self.legs.get(leg).map_or(0, |leg| leg.stopped_packets)
    }

    /// Whether the receiver of every leg is gone, so that nothing is sent
    /// but what looks for it. A few atomic loads.
    pub fn stopped(&self) -> bool {
        self.legs
            .iter()
            .all(|leg| leg.watch.as_ref().is_some_and(Watcher::stopped))
    }

    /// Packets sent on leg `leg` (0 for a leg that is not there).
    pub fn leg_sent(&self, leg: usize) -> u64 {
        self.legs.get(leg).map_or(0, |leg| leg.sent)
    }

    /// Packets that failed to send on leg `leg`, whatever the error, those
    /// not sent while it was away included (0 for a leg that is not
    /// there). A packet that failed on one leg of two and left on the other
    /// is no [`Sent::failed`].
    pub fn leg_failed(&self, leg: usize) -> u64 {
        self.legs.get(leg).map_or(0, |leg| leg.failed)
    }

    /// Whether leg `leg`'s interface is away now (see
    /// [`SendSession::interface_away`]; false for a leg that is not
    /// there). The other leg sends on meanwhile.
    pub fn leg_away(&self, leg: usize) -> bool {
        self.legs.get(leg).is_some_and(|leg| leg.away)
    }

    /// Packets not sent on leg `leg` while its interface was away.
    pub fn leg_away_packets(&self, leg: usize) -> u64 {
        self.legs.get(leg).map_or(0, |leg| leg.away_packets)
    }

    /// Tries at opening leg `leg`'s sockets again (see
    /// [`SendSession::reopen_attempts`]).
    pub fn leg_reopen_attempts(&self, leg: usize) -> u64 {
        self.legs.get(leg).map_or(0, |leg| leg.reopen_attempts)
    }

    /// How many calls of [SendSession::send_next] sent nothing because the
    /// machine had slept and the clock had no newer time yet: each waits
    /// one packet's time (1 ms by default), so this is about the packets
    /// not sent.
    pub fn held(&self) -> u64 {
        self.gate.held
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: `send_next` waits for a packet's time with `wait`
    /// instead of [`net::sleep_until`] (which `wait` should call), so a
    /// test can make the machine "sleep" during that wait.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn set_wait_for_test(&mut self, wait: fn(i64)) {
        self.wait = wait;
    }

    #[cfg(test)]
    fn set_monitor_for_test(&mut self, monitor: &'static sleep::SleepMonitor) {
        self.sleeps = monitor.cursor();
    }

    /// How many sleeps of the machine the session has acted on: held
    /// until the clock had a time again (timed by PTP), or moved its
    /// time on by the sleep (free-running).
    pub fn resumes(&self) -> u64 {
        self.gate.resumes
    }

    /// What a host should show once about how the stream was opened,
    /// sending going on regardless: a leg's unicast datagrams that could
    /// not be held to its interface, two unicast legs whose
    /// destinations the system routes by one interface, or another stream
    /// of this program sent to the same address and port. Empty for most
    /// streams. The DSCP marking has its own,
    /// [`SendSession::dscp_warning`].
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// How many packets were never sent because the sending thread
    /// stalled (or the clock jumped forward) past the 100 ms at which the
    /// stream rejoins the present, or past AES67-2023 clause 7.5's limit
    /// with [`SendConfig::late_burst`] off: their sequence numbers and timestamps
    /// are skipped, so a receiver reports them as lost. Not counted in
    /// [`SendSession::sent`].
    pub fn stalled_packets(&self) -> u64 {
        self.stalled_packets
    }

    /// How many times packets were skipped so
    /// ([`SendSession::stalled_packets`]). With [`SendConfig::late_burst`]
    /// off, many say that this machine wakes the sending thread too late to
    /// keep AES67-2023 clause 7.5's limit: give it real-time scheduling, or
    /// longer packets.
    pub fn stalls(&self) -> u64 {
        self.stalls
    }

    /// How many announcements of the stream have been sent, grandmaster
    /// changes and repeats included; a withdrawal is not one.
    pub fn announced(&self) -> u64 {
        self.announced
    }

    /// Whether the interface it sends from is away now: its sends fail as
    /// from an interface that is gone (see [`crate::link::is_gone`]), two
    /// in a row at least (one alone, from a routing blip say, is only a
    /// failed packet). The
    /// stream holds meanwhile: it keeps its time, and its packets are not
    /// sent ([`SendSession::away_packets`]; each is a [`Sent::failed`]).
    /// The first packet sent once it is back has the stream announced
    /// again from the start of its schedule, so that receivers that lost
    /// the announcement meanwhile hear it at once. Its sockets are opened
    /// again once the address is back ([`SendSession::reopen_attempts`]),
    /// and it stays away until a send works.
    ///
    /// On two legs: whether both are away. Each leg goes away, holds and
    /// comes back on its own ([`SendSession::leg_away`]), and the first
    /// packet sent on a leg that is back has the stream announced again
    /// from the start of its schedule, on both legs.
    pub fn interface_away(&self) -> bool {
        self.legs.iter().all(|leg| leg.away)
    }

    /// Packets not sent while the interface was away; on two legs, the
    /// sum of the legs' ([`SendSession::leg_away_packets`]).
    pub fn away_packets(&self) -> u64 {
        self.legs.iter().map(|leg| leg.away_packets).sum()
    }

    /// Times the interface went away; on two legs, the sum of the legs'.
    pub fn away_times(&self) -> u64 {
        self.legs.iter().map(|leg| leg.away_times).sum()
    }

    /// Tries at opening the session's sockets again. A socket is bound to
    /// the interface's address and sends multicast out of it, and one
    /// open across an unplugged adapter's return may stay broken (thought
    /// to be so on macOS: not verified on a Mac). So while the sends fail
    /// the sockets are opened again, as they were first:
    ///
    /// * away ([`SendSession::interface_away`]), when the sends on the old
    ///   sockets still fail a second after the address is the machine's
    ///   again (looked for at most once a second, by binding a socket to
    ///   it: no allocation). A fallback: on a Mac the old sockets did work
    ///   again by themselves after a 49 s adapter pull;
    /// * not away, but every send failing as from a gone interface
    ///   ([`crate::link::is_gone`]) for a second ([`crate::link::CHECK_NS`]).
    ///   Other errors (`EPERM`, `EMSGSIZE`, `ENOBUFS`) never reopen.
    ///
    /// The first try is then; while the sends still fail (the open
    /// failing, with "address not available" say, or the sends failing on
    /// the new sockets) it is tried again after 1 s, then 2, 4, up to
    /// every 30 s, until a send works or the session is dropped. It is
    /// never given up. The session stays away meanwhile, and the stream
    /// keeps its time: its sequence numbers and timestamps go on as if
    /// its packets had been sent. A reopened socket has a new source port
    /// (the system picks one): a receiver that keys a stream on its source
    /// port sees it change. Each try is on the sending thread, and
    /// allocates nothing (`socket`, `bind`, `setsockopt` and `close`).
    ///
    /// On two legs, the sum of the legs' ([`SendSession::leg_reopen_attempts`]).
    pub fn reopen_attempts(&self) -> u64 {
        self.legs.iter().map(|leg| leg.reopen_attempts).sum()
    }

    /// Why the stream goes out without the DSCP marking AES67 asks for
    /// (AF41), if the system refused it when the socket was opened (the
    /// first time it was, if again later): a host should show it once.
    /// Sending is not affected.
    pub fn dscp_warning(&self) -> Option<&str> {
        self.dscp_warning.as_deref()
    }

    /// Tries at opening the sockets again that failed (on two legs, the
    /// sum of the legs').
    pub fn reopen_failures(&self) -> u64 {
        self.legs.iter().map(|leg| leg.reopen_failures).sum()
    }

    /// Why the last try at opening the sockets again failed, while none
    /// has worked since (on two legs, the first leg's such failure, else
    /// the second's).
    pub fn reopen_failure(&self) -> Option<String> {
        let error = self.legs.iter().find_map(|leg| leg.reopen_error);
        error.map(|(kind, code)| {
            let error = code.map_or_else(|| io::Error::from(kind), io::Error::from_raw_os_error);
            format!("opening the stream's sockets again failed: {error}")
        })
    }

    /// For tests: makes the announcement schedule (1, 2, 4, 8, 16 s, then
    /// every 30 s) run `scale` times as fast, so that minutes of announcements pass in
    /// seconds. Not for use outside tests; it may change or go. The scale
    /// is held to 1 to 1,000 (30 s between announcements become 30 ms at
    /// most), so that no value makes a session announce on every packet.
    #[doc(hidden)]
    pub fn set_time_scale_for_tests(&mut self, scale: u32) {
        self.time_scale = scale.clamp(1, 1_000) as i64;
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the next packet [`SendSession::send_next`] sends is built,
    /// timed and counted in [`SendSession::sent`] as usual, and then not
    /// handed to the network (on any leg), as if the network had lost it. Called twice,
    /// the next two are dropped. For a test of what a receiver makes of a
    /// lost packet; nothing else changes.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn drop_next_packet_for_tests(&mut self) {
        self.drop_for_tests = self.drop_for_tests.saturating_add(1);
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: from now on, once [`crate::link::set_away_for_test`]
    /// has taken an address away, this session's sockets opened before
    /// that stay broken, their sends failing with "address not
    /// available", even after the address is back, until the session
    /// opens them again. What a socket bound to an unplugged adapter's
    /// address may do on macOS (not verified on a Mac).
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn keep_sockets_broken_after_away_for_test(&mut self) {
        self.stale_for_test = true;
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the next `n` tries at opening the sockets again fail
    /// with "address not available", as while an address is not back yet.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fail_next_reopens_for_test(&mut self, n: u32) {
        self.fail_reopens_for_test = n;
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the waits between tries at opening the sockets again,
    /// and between looks for the address, run `scale` times as fast (1 to
    /// 1,000).
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn set_reopen_time_scale_for_test(&mut self, scale: u32) {
        for leg in &mut self.legs {
            leg.retry.set_scale(scale);
        }
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the next `sends` sends on leg `leg` (0, the first; 1,
    /// the second) fail as from an interface that is gone, as if that
    /// leg's network had gone away; the other leg is not touched. Called
    /// again, the count is replaced. A leg that is not there is ignored.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fail_next_sends_on_leg_for_tests(&mut self, leg: usize, sends: u32) {
        self.refuse_next_sends_on_leg_for_tests(leg, sends, NETWORK_DOWN);
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: the next `packets` packets on leg `leg` (0, the first;
    /// 1, the second) are counted sent there and not handed to the
    /// network, as if that leg's network had lost them; the other leg is
    /// not touched, and nothing goes away or is opened again. Called
    /// again, the count is replaced. A leg that is not there is ignored.
    /// For a test of what a receiver of both legs makes of one leg's loss.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn drop_next_packets_on_leg_for_tests(&mut self, leg: usize, packets: u32) {
        if let Some(leg) = self.legs.get_mut(leg) {
            leg.drop_sends_for_test = packets;
        }
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: as [`SendSession::fail_next_sends_on_leg_for_tests`],
    /// the sends failing with the system error `os_error` instead (a
    /// full queue, `EAGAIN`, or `ENOBUFS`, say: errors that are not the
    /// interface's, so neither away nor reopened).
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn refuse_next_sends_on_leg_for_tests(&mut self, leg: usize, sends: u32, os_error: i32) {
        if let Some(leg) = self.legs.get_mut(leg) {
            leg.fail_sends_for_test = sends;
            leg.fail_error_for_test = os_error;
        }
    }

    /// Whether to drop this packet for a test: never without `test-hooks`.
    #[cfg(feature = "test-hooks")]
    fn dropped_for_tests(&mut self) -> bool {
        let drop = self.drop_for_tests > 0;
        self.drop_for_tests = self.drop_for_tests.saturating_sub(1);
        drop
    }

    #[cfg(not(feature = "test-hooks"))]
    fn dropped_for_tests(&mut self) -> bool {
        false
    }

    /// Whether this send is to fail as from a gone interface, for a unit
    /// test: never outside one.
    #[cfg(test)]
    fn failed_for_tests(&mut self) -> bool {
        let fail = self.fail_for_tests > 0;
        self.fail_for_tests = self.fail_for_tests.saturating_sub(1);
        fail
    }

    #[cfg(not(test))]
    fn failed_for_tests(&mut self) -> bool {
        false
    }

    /// A sleep the session has not seen yet: the record's count up to it,
    /// and how long.
    fn sleep_sign(&mut self) -> Option<(u64, i64)> {
        let slept = self.sleeps.check()?;
        Some((self.sleeps.seen(), slept))
    }

    /// Free-running after a sleep: the time carries on as if its clock had
    /// run through it, and the stream is timed afresh.
    fn reseed(&mut self, slept: i64) {
        self.model.ptp_ref = self.model.ptp_ref.saturating_add(slept);
        self.frame = None;
    }

    /// Whether the machine slept since this call of
    /// [`SendSession::send_next`] began: the packet timed before the sleep
    /// is then not to be sent, and the stream is timed afresh. Also while
    /// another thread is recording a sleep: the packet waits for it to be
    /// told.
    fn slept_meanwhile(&mut self) -> bool {
        if let Some(sign) = self.sleep_sign() {
            match self.gate.step(Some(sign), self.ptp.is_some(), None, false) {
                Gate::Reseed(slept) => self.reseed(slept),
                _ => self.frame = None,
            }
            return true;
        }
        self.sleeps.recording()
    }

    /// Goes on from the present instead of from `frame`, whose packet is
    /// too late (or far too early) at local time `now`: from the next
    /// packet, or, keeping AES67-2023 clause 7.5's limit
    /// ([`SendConfig::late_burst`] off), from the first packet still within
    /// it, so that no more is lost than the limit asks.
    ///
    /// Forward, the packets not sent are skipped in the sequence numbers
    /// too, by however many there were modulo 2^16, so that sequence and
    /// timestamp keep the same relation at any length of stall (ST 2110-10
    /// clause 7.7.1) and a receiver counts them lost. Not back (a clock
    /// stepped back), where no step is regular.
    fn rejoin(&mut self, frame: i64, now: i64) {
        let late = self.model.local_ns(self.media.ptp_ns(frame + self.frames)) < now;
        let next = if late && self.latest_ns < RESYNC_NS {
            // Three quarters of the limit back, so that the next wake, a
            // little late again, does not skip as well: at the limit itself
            // only one to two packet times would be left.
            self.next_packet(now - self.latest_ns / 4 * 3)
        } else {
            self.next_packet(now)
        };
        let skipped = (next - frame) / self.frames;
        if skipped > 0 {
            // Truncation is the modulo 2^16 wanted.
            self.packetizer.skip(skipped as u16);
            self.stalled_packets = self.stalled_packets.saturating_add(skipped as u64);
            self.stalls += 1;
        }
        self.frame = Some(next);
    }

    fn next_packet(&self, now: i64) -> i64 {
        let frame = self.media.frame(self.model.ptp_ns(now));
        frame - frame.rem_euclid(self.frames) + self.frames
    }

    /// Waits until the next packet is due, sends it, and announces the
    /// stream when an announcement is due.
    ///
    /// For a host's sending thread, which calls it once per packet. Once
    /// the first packet has gone (the first call sets up the sleeps, once
    /// per process), a call:
    ///
    /// * allocates and frees nothing, whether it sends a packet, announces
    ///   the stream again, or finds that the grandmaster has changed (the
    ///   new description is written into buffers made by
    ///   [`SendSession::open`]; one that did not fit would be kept off the
    ///   network and counted, see [`SendSession::announcement_overflows`]);
    /// * takes no lock that another thread can hold: the clock is read
    ///   with [`PtpService::try_clock`] (the last model is kept when a
    ///   write is under way), and the grandmaster with
    ///   [`PtpService::try_status_snapshot`], on every packet (the last
    ///   one is kept when a write is under way). No thread of the
    ///   session's own is involved. The service's own threads publish the
    ///   grandmaster at the end of each pass that changes it (a message
    ///   handled, or the timer's look, which runs every 2 ms), so a
    ///   change is seen at most one such pass plus one packet after it
    ///   happens: derived, not measured, about 2 ms for the timer plus
    ///   the pass's own time, plus 1 ms, the interval of the packets
    ///   (48 frames at 48 kHz), so about 3 ms; a change heard in a message
    ///   is published as the message is handled, and seen one packet
    ///   later;
    /// * calls these system calls, and no others: `sendto` for the packet
    ///   (one per call, on a UDP socket that is not set non-blocking, so
    ///   it can block as the kernel's send queue does; on two legs, one per
    ///   leg, the first leg's first, on non-blocking sockets, so a full
    ///   queue fails that leg's send instead), `sendto` again on
    ///   the SAP socket when an announcement is due (5 in the first 31 s
    ///   of a stream, then one every 30 s; one per leg), and the sleep that waits for
    ///   the packet's time: `clock_nanosleep` or `nanosleep`, in naps that
    ///   keep the processor out of its slow sleep states (see
    ///   [`net::sleep_until`]), so several a packet on a machine that has
    ///   such states. Reading the time (`clock_gettime`, of the local
    ///   clock and, to notice a sleep, of `CLOCK_BOOTTIME` on Linux or
    ///   `CLOCK_MONOTONIC_RAW` on macOS: see [`crate::sleep::slept_ns`])
    ///   goes through the vDSO on Linux, without entering the kernel.
    ///   While its sends fail, it also opens its sockets again
    ///   ([`SendSession::reopen_attempts`]; on two legs, the failing leg's
    ///   only, after both legs' sends of the packet, so the other leg's
    ///   packet has left first; the next packet can then be late by the
    ///   reopen's time, but the stream's timing does not move): `socket`, `bind`,
    ///   `setsockopt` and `close`, at a look for the address (at most
    ///   once a second while away) and at each try (at once, then 1, 2,
    ///   4 s, up to every 30 s). These allocate nothing either.
    ///
    /// **After the machine sleeps** the local clock has stopped while the
    /// network's time ran on, so the model held is behind by the sleep.
    /// The session reads the same record of sleeps as its clock service
    /// ([`crate::sleep::monitor`]), at the start of each call and again as
    /// the last thing before the packet leaves (a sleep almost always
    /// falls in the wait for the packet's time, whose clock stopped), so
    /// no packet timed before a sleep leaves after it:
    /// * timed by PTP, it sends nothing until the service has acted on that
    ///   sleep ([`StatusSnapshot::resumes`]) and is locked again, so at a
    ///   time given after it ([`crate::ordinary_clock::PtpEvent::Resumed`]),
    ///   then times the stream afresh from that time, as after a step. Each
    ///   call meanwhile waits one packet's time and returns `resynced`; they
    ///   are counted by [SendSession::held]. Nothing else ends the hold:
    ///   a service locked but not yet acting on the sleep has run no pass
    ///   since the wake and still has the time from before it. If the
    ///   service never has a time again (its leader is gone and it
    ///   may not serve), it holds for good: better than sending a stream
    ///   stamped minutes off;
    /// * free-running, its time moves on by the sleep and the stream is
    ///   timed afresh from it, so it stays on the system clock's time
    ///   it started on (to the accuracy of the sleep's measure). The
    ///   description does not change.
    ///
    /// [SendSession::resumes] counts both. Holding allocates nothing.
    ///
    /// What is not guaranteed: how long `sendto` and the sleep take, and
    /// the system's scheduling of the thread (see [`crate::realtime`] for
    /// asking for a real-time priority); a [`PacketSource`] that allocates
    /// or locks (the source's `fill` is called here, and is the caller's);
    /// and the call that resynchronises after a stall, which only reads
    /// the clock. The first call that sleeps allocates, once per process,
    /// to read the processor's sleep states from `/sys` (Linux); the
    /// calls after it do not.
    pub fn send_next(&mut self, source: &mut dyn PacketSource) -> Sent {
        let resynced = Sent {
            late_ns: 0,
            resynced: true,
            grandmaster_changed: false,
            failed: false,
            left_out: false,
            stopped: false,
        };
        // The status before the time: a time read after a status is from
        // that pass or a later one.
        let sign = self.sleep_sign();
        // A sleep being recorded by another thread this moment: not yet
        // told, but no time from before it may be used. Next call tells it.
        if sign.is_none() && self.sleeps.recording() {
            (self.wait)(local_now_ns() + self.packet_ns / 8);
            return resynced;
        }
        let status = self.ptp.as_ref().and_then(|ptp| ptp.try_status_snapshot());
        let locked = self.ptp.as_ref().and_then(|ptp| ptp.try_clock()).flatten();
        match self
            .gate
            .step(sign, self.ptp.is_some(), status, locked.is_some())
        {
            Gate::Send => {
                if let Some(locked) = locked {
                    self.model = locked; // otherwise hold the last model
                }
            }
            Gate::Hold => {
                (self.wait)(local_now_ns() + self.packet_ns);
                return resynced;
            }
            Gate::Reanchor => {
                // Timed afresh from the new time, as after a step.
                if let Some(locked) = locked {
                    self.model = locked; // there always is one here
                }
                self.frame = None;
                return resynced;
            }
            Gate::Reseed(slept) => {
                self.reseed(slept);
                return resynced;
            }
        }
        let frame = match self.frame {
            Some(frame) => frame,
            None => self.next_packet(local_now_ns()),
        };
        // A packet leaves once its last frame has been "captured".
        let due = self.model.local_ns(self.media.ptp_ns(frame + self.frames));
        let now = local_now_ns();
        if now - due > self.latest_ns || due - now > RESYNC_NS {
            // This machine stalled, or the clock stepped.
            self.rejoin(frame, now);
            return resynced;
        }
        (self.wait)(due);
        let woken = local_now_ns();
        let late_ns = woken - due;
        if self.latest_ns < RESYNC_NS && late_ns > self.latest_ns {
            // Woken too late for this packet, with the limit to keep; with the
            // late burst it goes, and the next call sees the stall. A sleep of the machine first:
            // it is not a stall, and is told from one below.
            if !self.slept_meanwhile() {
                self.rejoin(frame, woken);
            }
            return resynced;
        }

        let fits = fits(source, self.media.sample_rate, self.width());
        let first_frame = match fits {
            true => source.fill(frame, &self.model, &self.media, &mut self.samples),
            // One for another format: silence rather than audio in the
            // wrong channels or at the wrong speed.
            false => {
                self.samples.fill(0.0);
                frame
            }
        };
        let left_out = fits && source.left_out();
        if self.stopped() {
            // What goes out now only looks for the receiver, a packet every
            // 50 ms at times: silence, not clicks of the programme.
            self.samples.fill(0.0);
        }
        if self.numbered {
            // By the packet's place, not the time its audio is stamped with;
            // whole, as `next_packet` cuts at multiples. Truncation is the
            // modulo 2^16 wanted.
            self.packetizer.number((frame / self.frames) as u16);
        }
        // The media frame count, not the timestamp, sets AM824's AES3
        // block phase: it is continuous, and the same on both legs.
        let encoded = self.packetizer.packet_at(
            first_frame,
            self.media.timestamp(first_frame),
            &self.samples,
            &mut self.packet,
        );
        // Counted at encoding, whether or not the packet then leaves.
        self.non_finite += encoded.non_finite as u64;
        self.subnormal += encoded.subnormal as u64;
        // The last thing before the packet leaves: a sleep almost always
        // falls in the wait above (its clock stopped), or in the source's
        // fill, and then this packet is stamped from before it.
        if self.slept_meanwhile() {
            self.publish_counts();
            return resynced;
        }
        let now = local_now_ns();
        if self.latest_ns < RESYNC_NS && now - due > self.latest_ns {
            // Late since it was woken: the source held it up, or the thread
            // was. Its number is spent; the rest are skipped as above.
            let stalls = self.stalls;
            self.stalled_packets = self.stalled_packets.saturating_add(1);
            self.rejoin(frame + self.frames, now);
            self.stalls = stalls + 1;
            self.publish_counts();
            return resynced;
        }
        // Left out: built, so that its number is spent, and not sent.
        let (tried, left) = match left_out {
            true => (true, true),
            false => self.send_on_every_leg(),
        };
        self.left_out += u64::from(left_out);
        // Once a packet time, after the packet is sent: no allocation, lock
        // or wait.
        self.publish_counts();
        self.frame = Some(frame + self.frames);

        let now = local_now_ns();
        let mut grandmaster_changed = false;
        // The description names the grandmaster, or says its time is
        // traceable (ST 2110-10 clause 8.2), so a new one, or a change of
        // what its Announce says, means a new version of the session,
        // announced straight away. Looked at on every packet: a few atomic
        // loads.
        let status = self.ptp.as_ref().and_then(|ptp| ptp.try_status_snapshot());
        if let Some(quality) = self
            .ptp
            .as_ref()
            .and_then(|ptp| ptp.try_grandmaster_quality())
        {
            self.traceable = describe_traceable(quality, self.name_grandmaster);
        }
        // With no grandmaster any more the stream runs on this computer's own
        // clock: the last one stays named, as whose time it was, but that is
        // not traceable time.
        let (grandmaster, traceable) = match status {
            None => (None, self.traceable),
            Some(status) => match (status.grandmaster, &self.announcement.stream.ref_clock) {
                (None, RefClock::Ptp { grandmaster, .. }) => (Some(*grandmaster), false),
                (followed, _) => (followed, self.traceable),
            },
        };
        if grandmaster.is_some_and(|g| {
            self.announcement
                .follow_clock(g, traceable, &self.announced_version)
        }) {
            self.announced_version
                .fetch_max(self.announcement.stream.session_version, Ordering::Relaxed);
            (self.next_sap, self.announcements) = (0, 0);
            grandmaster_changed = true;
        }
        if self.announce && now >= self.next_sap {
            let wait = SAP_BURST_S
                .get(self.announcements)
                .map(|s| s * 1_000_000_000 / self.time_scale);
            self.next_sap = now + wait.unwrap_or(SAP_INTERVAL_NS / self.time_scale);
            self.announcements += 1;
            self.announced += 1;
            // The same packet on every leg, its origin the first leg's.
            for leg in &self.legs {
                let _ = leg
                    .sap_socket
                    .send_to(self.announcement.packet(), self.sap_to);
            }
        }
        Sent {
            late_ns,
            resynced: false,
            grandmaster_changed,
            failed: tried && !left,
            left_out,
            stopped: !tried,
        }
    }

    /// Tells receivers the stream is gone rather than leaving them to time
    /// out. Said three times, since one lost packet would leave the stream
    /// listed until then. The withdrawal carries the whole description, as
    /// a Dante device's does: Dante Controller ignores one that carries
    /// only the origin line. Done once; on drop if not before. A stream
    /// that was never announced is not withdrawn.
    ///
    /// It takes 40 ms, for the pauses between. To withdraw several streams:
    /// [`SendSession::withdraw_all`].
    pub fn withdraw(&mut self) {
        if !self.leave() {
            return;
        }
        for n in 0..WITHDRAWALS {
            pause_before(n);
            self.say_withdrawn();
        }
    }

    /// Withdraws several streams at once, as [`SendSession::withdraw`] does
    /// one: the pauses are shared, so it takes 40 ms for any number of them.
    /// Those withdrawn already, or never announced, are passed over; none
    /// is withdrawn again as it drops.
    pub fn withdraw_all<'a>(sessions: impl IntoIterator<Item = &'a mut SendSession>) {
        let mut going: Vec<&mut SendSession> = sessions
            .into_iter()
            .filter_map(|session| session.leave().then_some(session))
            .collect();
        if going.is_empty() {
            return;
        }
        for n in 0..WITHDRAWALS {
            pause_before(n);
            for session in &mut going {
                session.say_withdrawn();
            }
        }
    }

    /// The stream is withdrawn from now on: whether that is to be said (not
    /// a second time, nor for one never announced).
    fn leave(&mut self) -> bool {
        !std::mem::replace(&mut self.withdrawn, true) && self.announcements > 0
    }

    /// Sends the withdrawal once, on every leg.
    fn say_withdrawn(&mut self) {
        let (legs, to) = (&self.legs, self.sap_to);
        self.announcement.withdrawal(|withdrawal| {
            for leg in legs {
                let _ = leg.sap_socket.send_to(withdrawal, to);
            }
        });
    }
}

/// How often a withdrawal is said, and the pause between two.
const WITHDRAWALS: u32 = 3;

fn pause_before(n: u32) {
    if n > 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl SendSession {
    /// Sends the packet built (`self.packet`) on every leg, the first
    /// first: the same bytes, one `sendto` each, one right after the other.
    /// Only then is each leg's outcome counted and its away and reopen
    /// states run, so that one leg's failure, and the opening of its
    /// sockets again, never comes before the other leg's send. Whether it
    /// was to be sent on any leg (none: every receiver is gone), and whether
    /// it left on at least one. No allocation.
    fn send_on_every_leg(&mut self) -> (bool, bool) {
        let dropped = self.dropped_for_tests();
        let fail_first = !dropped && self.failed_for_tests();
        let stale = self.stale_for_test;
        let mut results: [Option<io::Result<usize>>; MAX_LEGS] = [None, None];
        for (n, (leg, result)) in self.legs.iter_mut().zip(&mut results).enumerate() {
            if leg.watch.as_mut().is_some_and(|watch| !watch.admits()) {
                leg.stopped_packets += 1;
                continue;
            }
            *result = Some(if dropped {
                Ok(0)
            } else {
                leg.send(&self.packet, fail_first && n == 0, stale)
            });
        }
        let tried = results.iter().any(Option::is_some);
        let now = local_now_ns();
        let mut reopening = Reopening {
            ttl: self.ttl,
            fail_for_test: &mut self.fail_reopens_for_test,
            dscp_warning: &mut self.dscp_warning,
        };
        let (mut left, mut back) = (false, false);
        for (leg, result) in self.legs.iter_mut().zip(&mut results) {
            if let Some(result) = result.take() {
                if let Outcome::Sent { back: was_away } = leg.settle(result, now, &mut reopening) {
                    left = true;
                    back |= was_away;
                    if let Some(watch) = &mut leg.watch {
                        watch.sent(&self.packet, now);
                    }
                    if let Some(reports) = &mut leg.reports {
                        reports.sent(&self.packet, now, self.model.ptp_ns(now));
                    }
                }
            }
        }
        if back {
            // Back: announced again from the start of its schedule.
            (self.next_sap, self.announcements) = (0, 0);
        }
        self.sent += u64::from(left);
        (tried, left)
    }

    /// Publishes the counts for [`SendCountsReader`]s.
    fn publish_counts(&self) {
        self.counts.write(self.counts().words());
    }

    /// As [`LegOut::recover`] for the first leg, for a unit test.
    #[cfg(test)]
    fn recover(&mut self, now: i64) {
        let mut reopening = Reopening {
            ttl: self.ttl,
            fail_for_test: &mut self.fail_reopens_for_test,
            dscp_warning: &mut self.dscp_warning,
        };
        self.legs[0].recover(now, &mut reopening);
    }
}

impl SendSession {
    /// Lets the stream go without withdrawing its announcement, for a
    /// session a newer one of the same stream (the same session id) has
    /// replaced: the old one's withdrawal, arriving after the new
    /// announcement, could make a receiver drop that. Receivers take the
    /// newer version's announcement in place of the old.
    ///
    /// The caller's duty: call it only once the newer session has been
    /// announced (or will be, and is then withdrawn in its turn). Otherwise
    /// nothing ever withdraws the stream, and receivers list it until their
    /// announcement timeout.
    pub fn leave_announced(&mut self) {
        self.withdrawn = true;
    }
}

impl Drop for SendSession {
    fn drop(&mut self) {
        self.withdraw();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn snapshot(locked: bool, generation: u64, resumes: u64) -> Option<StatusSnapshot> {
        Some(StatusSnapshot {
            grandmaster: Some(ClockIdentity([7; 8])),
            domain: 0,
            locked,
            serving: false,
            generation,
            resumes,
        })
    }

    const MS: i64 = 1_000_000;

    #[test]
    fn the_ttl_asked_for_is_the_sockets_and_the_descriptions() {
        let open = |to: [u8; 4], ttl| {
            let mut config = SendConfig::new("ttl", 2);
            config.destination = Some(to.into());
            config.ttl = ttl;
            let model = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
            SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap()
        };
        let group = [239, 69, 200, 1];
        for (ttl, expected) in [(None, 32), (Some(1), 1), (Some(64), 64), (Some(0), 1)] {
            let session = open(group, ttl);
            assert_eq!(session.legs[0].socket.multicast_ttl_v4().unwrap(), expected);
            let line = format!("c=IN IP4 239.69.200.1/{expected}\r\n");
            assert!(session.description().contains(&line));
        }
        let system = open([127, 0, 0, 1], None).legs[0].socket.ttl().unwrap();
        assert!(system > 32, "the system's own, not multicast's: {system}");
        assert_eq!(
            open([127, 0, 0, 1], Some(5)).legs[0].socket.ttl().unwrap(),
            5
        );
    }

    #[test]
    fn a_plain_stream_to_a_public_address_is_warned_about() {
        for quiet in [
            [10, 0, 0, 1],
            [100, 64, 0, 1],
            [239, 69, 0, 1],
            [127, 0, 0, 1],
        ] {
            assert_eq!(public_warning(quiet.into()), None);
        }
        let warning = public_warning([8, 8, 8, 8].into()).unwrap();
        assert!(warning.starts_with("8.8.8.8 is a public address"));
        assert!(warning.contains("unencrypted"));
    }

    #[test]
    fn a_sleep_holds_through_the_stale_window_until_the_service_acted_and_relocked() {
        let mut gate = ResumeGate::default();
        let step =
            |gate: &mut ResumeGate, sign, status, has_time| gate.step(sign, true, status, has_time);
        for _ in 0..10 {
            assert_eq!(
                step(&mut gate, None, snapshot(true, 3, 0), true),
                Gate::Send
            );
        }
        // Woken: the session saw sleep 1 first; the service still says
        // locked, with the old time, and has not acted.
        let sign = Some((1, 276_000 * MS));
        assert_eq!(
            step(&mut gate, sign, snapshot(true, 3, 0), true),
            Gate::Hold
        );
        assert_eq!(
            step(&mut gate, None, snapshot(true, 3, 0), true),
            Gate::Hold
        );
        // It acted: not locked.
        for _ in 0..900 {
            assert_eq!(
                step(&mut gate, None, snapshot(false, 3, 1), false),
                Gate::Hold
            );
        }
        // A write under way, or a time not there to take: still holding.
        assert_eq!(step(&mut gate, None, None, true), Gate::Hold);
        assert_eq!(
            step(&mut gate, None, snapshot(true, 4, 1), false),
            Gate::Hold
        );
        // Relocked after acting on that sleep.
        assert_eq!(
            step(&mut gate, None, snapshot(true, 4, 1), true),
            Gate::Reanchor
        );
        assert_eq!(
            step(&mut gate, None, snapshot(true, 4, 1), true),
            Gate::Send
        );
        assert_eq!((gate.held, gate.resumes), (904, 1));
    }

    #[test]
    fn a_service_that_already_acted_and_relocked_is_taken_at_once() {
        let mut gate = ResumeGate::default();
        assert_eq!(
            gate.step(None, true, snapshot(true, 2, 4), true),
            Gate::Send
        );
        assert_eq!(
            gate.step(Some((5, 5_000 * MS)), true, snapshot(true, 3, 5), true),
            Gate::Reanchor
        );
        assert_eq!(gate.held, 0);
    }

    #[test]
    fn a_higher_generation_alone_does_not_release() {
        // Locked at a newer generation, but from a step before the service
        // acted on this sleep: still the old time.
        let mut gate = ResumeGate::default();
        assert_eq!(
            gate.step(Some((2, 60 * MS)), true, snapshot(true, 9, 1), true),
            Gate::Hold
        );
        assert_eq!(
            gate.step(None, true, snapshot(true, 10, 1), true),
            Gate::Hold
        );
        assert_eq!(
            gate.step(None, true, snapshot(true, 11, 2), true),
            Gate::Reanchor
        );
    }

    #[test]
    fn a_session_holds_for_as_long_as_the_service_has_not_acted_on_the_sleep() {
        // Locked and with a time, but its resumes below the sleep's count:
        // the service has run no pass since the wake, so that snapshot and
        // time are from before the sleep. However long that lasts (its
        // threads stalled, or dead), the session sends nothing on it.
        let mut gate = ResumeGate::default();
        assert_eq!(
            gate.step(Some((3, 60 * MS)), true, snapshot(true, 0, 2), true),
            Gate::Hold
        );
        // A packet's time each, 100,000 calls: 100 s.
        for _ in 0..100_000 {
            assert_eq!(
                gate.step(None, true, snapshot(true, 0, 2), true),
                Gate::Hold
            );
        }
        assert_eq!((gate.held, gate.resumes), (100_001, 1));
        // Acted on, relocked: then it goes on.
        assert_eq!(
            gate.step(None, true, snapshot(true, 1, 3), true),
            Gate::Reanchor
        );
    }

    #[test]
    fn a_second_sleep_while_holding_is_waited_for_too() {
        let mut gate = ResumeGate::default();
        gate.step(Some((1, 60 * MS)), true, snapshot(false, 0, 1), false);
        assert_eq!(
            gate.step(Some((2, 3_000 * MS)), true, snapshot(true, 1, 1), true),
            Gate::Hold
        );
        assert_eq!(
            gate.step(None, true, snapshot(true, 2, 2), true),
            Gate::Reanchor
        );
        assert_eq!(gate.resumes, 1);
    }

    #[test]
    fn a_lost_lock_alone_is_no_sleep_and_does_not_hold() {
        // As before: the last model is kept and sending goes on.
        let mut gate = ResumeGate::default();
        assert_eq!(
            gate.step(None, true, snapshot(true, 0, 0), true),
            Gate::Send
        );
        assert_eq!(
            gate.step(None, true, snapshot(false, 0, 0), false),
            Gate::Send
        );
        assert_eq!(
            gate.step(None, true, snapshot(true, 1, 0), true),
            Gate::Send
        );
    }

    #[test]
    fn a_free_running_session_moves_its_time_on_once_per_sleep() {
        let mut gate = ResumeGate::default();
        assert_eq!(gate.step(None, false, None, false), Gate::Send);
        assert_eq!(
            gate.step(Some((1, 276_000 * MS)), false, None, false),
            Gate::Reseed(276_000 * MS)
        );
        assert_eq!(gate.step(None, false, None, false), Gate::Send);
        assert_eq!((gate.held, gate.resumes), (0, 1));
    }

    /// A member of `group` on `interface`, port 5004, for as long as it is
    /// held, so that a session's packets there have somewhere to go: on
    /// Windows a send on loopback to a group no socket of the machine has
    /// joined fails (see the test below).
    fn member_on(interface: Ipv4Addr, group: Ipv4Addr) -> std::net::UdpSocket {
        net::open_receiver(group, 5004, interface, true).expect("a member on loopback")
    }

    /// A session's own socket sends on loopback to a group a socket of
    /// this machine has joined, and, except on Windows, to one nobody
    /// joined. Windows may refuse that one with `WSAENETUNREACH` (10051),
    /// seen on CI's runner (run 49231406983) and on a real Windows 11
    /// machine; the same machine later sent to any group on loopback,
    /// joined or not, with no change but what other programs had joined
    /// there meanwhile (2026-12-16). So on Windows either answer passes,
    /// and any other error fails. CI prints both answers with --nocapture.
    #[test]
    fn a_session_sends_on_loopback_to_a_heard_and_an_unheard_group() {
        let (heard, unheard) = (
            Ipv4Addr::new(239, 69, 250, 84),
            Ipv4Addr::new(239, 69, 250, 85),
        );
        let _member = member_on(Ipv4Addr::LOCALHOST, heard);
        let mut config = SendConfig::new("heard and unheard", 2);
        config.destination = Some(heard);
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        let packet = [0u8; 300];
        let to_heard = session.legs[0].socket.send_to(&packet, session.legs[0].to);
        let to_unheard = session.legs[0].socket.send_to(
            &packet,
            SocketAddrV4::new(unheard, session.legs[0].to.port()),
        );
        eprintln!("to a heard group: {to_heard:?}; to an unheard group: {to_unheard:?}");
        to_heard.expect("a send to a heard group on loopback");
        if cfg!(windows) {
            if let Err(error) = to_unheard {
                assert_eq!(error.raw_os_error(), Some(10051), "{error:?}");
            }
        } else {
            to_unheard.expect("a send to an unheard group on loopback");
        }
    }

    /// A send that is given the refusal of an earlier packet (Microsoft's
    /// documentation has WSAECONNRESET there) costs no packet: it is made
    /// again, once. Any other error is not.
    #[test]
    fn a_send_given_an_earlier_refusal_is_made_again_once() {
        let to = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = to.local_addr().unwrap().port();
        let mut config = SendConfig::new("refused", 2);
        config.destination = Some(Ipv4Addr::LOCALHOST);
        config.port = port;
        config.keep_alive = KeepAlive::Off;
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        let leg = &mut session.legs[0];
        #[cfg(windows)]
        let refused = windows_sys::Win32::Networking::WinSock::WSAECONNRESET;
        #[cfg(unix)]
        let refused = libc::ECONNRESET;
        for (error, fail, sent) in [
            (refused, 1, true),
            (refused, 2, false),
            (NETWORK_DOWN, 1, false),
        ] {
            (leg.fail_error_for_test, leg.fail_sends_for_test) = (error, fail);
            assert_eq!(leg.send(&[0; 300], false, false).is_ok(), sent, "{error}");
            leg.fail_sends_for_test = 0;
        }
        // One came, and no second. macOS hands a packet on loopback over a moment later.
        to.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        to.recv(&mut [0; 300]).expect("the packet made again");
        to.set_nonblocking(true).unwrap();
        assert!(to.recv(&mut [0; 300]).is_err());
    }

    /// The record of sleeps of the test below, and whether its next wait
    /// "sleeps".
    static SLEEPS_IN_WAIT: sleep::SleepMonitor = sleep::SleepMonitor::new();
    static SLEEP_IN_NEXT_WAIT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn waiting_and_sleeping(until: i64) {
        net::sleep_until(until);
        if SLEEP_IN_NEXT_WAIT.swap(false, Ordering::SeqCst) {
            SLEEPS_IN_WAIT.fake_sleep_for_test(276_000 * MS);
        }
    }

    #[test]
    fn a_sleep_during_the_wait_for_a_packet_keeps_that_packet_and_moves_the_time_on() {
        let interface = crate::env_alias::var("ANYWAY_STREAM_TEST_INTERFACE")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(Ipv4Addr::LOCALHOST);
        let mut config = SendConfig::new("sleep in the wait", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 250, 79));
        let _member = member_on(interface, Ipv4Addr::new(239, 69, 250, 79));
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(interface, config, None, model).unwrap();
        session.set_monitor_for_test(&SLEEPS_IN_WAIT);
        session.set_wait_for_test(waiting_and_sleeping);
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        // When the last packet before the sleep was asked for, and how
        // late it left: the bounds below are from these, not from how
        // promptly a runner schedules the test.
        let (mut asked, mut late) = (0, 0);
        for n in 0..5 {
            asked = local_now_ns();
            let packet = session.send_next(&mut tone);
            assert!(!packet.resynced && !packet.failed, "packet {n}: {packet:?}");
            late = packet.late_ns;
        }
        let (sent, frame) = (session.sent(), session.frame.unwrap());
        SLEEP_IN_NEXT_WAIT.store(true, Ordering::SeqCst);
        let during = session.send_next(&mut tone);
        // The packet waited for is not sent: it was timed before the sleep.
        assert!(during.resynced);
        assert_eq!(session.sent(), sent);
        assert_eq!(session.resumes(), 1);
        let moved = session.model.ptp_ref - model.ptp_ref;
        assert!((moved - 276_000 * MS).abs() < MS, "{moved}");
        // Timed afresh: the next packet's frames are the sleep further on.
        let after = session.send_next(&mut tone);
        let done = local_now_ns();
        assert!(!after.resynced && !after.failed, "{after:?}");
        assert_eq!(session.sent(), sent + 1);
        let jumped = session.frame.unwrap() - frame;
        // The frames moved on by the sleep, plus the time that passed
        // between the old next packet's due time and the new one's timing:
        // at least the sleep, less a packet of rounding each way; at most
        // the sleep plus the time measured here since the last packet
        // before it was asked for (its due time is no earlier than that,
        // less how late it left), plus the same rounding.
        let slept = 276 * SAMPLE_RATE as i64;
        let passed = (done - asked + late.max(0)) * SAMPLE_RATE as i64 / 1_000_000_000;
        assert!(
            jumped >= slept - 2 * FRAMES && jumped <= slept + passed + 2 * FRAMES,
            "jumped {jumped} frames: the sleep is {slept}, {passed} passed meanwhile"
        );
    }

    /// The RTP header's sequence number and timestamp of the packet last
    /// built.
    fn last_header(session: &SendSession) -> (u16, u32) {
        let packet = crate::proto::rtp::RtpPacket::parse(&session.packet).unwrap();
        (packet.header.sequence, packet.header.timestamp)
    }

    /// ST 2110-10 clause 7.7.1: timestamps step by one packet time per
    /// packet. After a stall of the sending thread (150 ms here, past the
    /// 100 ms at which the stream rejoins the present) the timestamp skips
    /// the packets not sent, and the sequence number skips as many, so a
    /// receiver sees packets lost, not a timestamp out of step with the
    /// sequence.
    #[test]
    fn after_a_stall_the_sequence_skips_as_far_as_the_timestamp() {
        let mut config = SendConfig::new("stall test", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 253, 51));
        let _member = member_on(Ipv4Addr::LOCALHOST, Ipv4Addr::new(239, 69, 253, 51));
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        for _ in 0..20 {
            session.send_next(&mut tone);
        }
        let (sequence, timestamp) = last_header(&session);
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            session.send_next(&mut tone).resynced,
            "rejoined the present"
        );
        let sent = session.send_next(&mut tone);
        assert!(!sent.resynced && !sent.failed, "{sent:?}");
        let (after_sequence, after_timestamp) = last_header(&session);
        let packets = after_timestamp.wrapping_sub(timestamp) / FRAMES as u32;
        assert!(packets >= 150, "{packets} packet times skipped");
        assert_eq!(
            u32::from(after_sequence.wrapping_sub(sequence)),
            packets,
            "the sequence number keeps step with the timestamp"
        );
        assert_eq!(session.stalled_packets(), u64::from(packets) - 1);
    }

    #[test]
    fn the_latest_a_packet_may_leave_is_clause_7_5s_without_the_burst() {
        for (frames, rate, ns) in [
            (6, 48_000, 2_125_000),
            (12, 48_000, 4_250_000),
            (48, 48_000, 17_000_000),
            (48, 44_100, 17_000_000),
            (192, 48_000, 17_000_000),
            (12, 96_000, 2_125_000),
        ] {
            assert_eq!(latest_ns(false, frames, rate), ns, "{frames} at {rate}");
            assert_eq!(latest_ns(true, frames, rate), RESYNC_NS);
        }
    }

    /// How late [`woken_late`] wakes its caller next, once, ns.
    static WAKE_LATE_NS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    fn woken_late(due: i64) {
        net::sleep_until(due + WAKE_LATE_NS.swap(0, Ordering::SeqCst));
    }

    /// `aes67.late-burst`, at 125 us, 1 ms and 4 ms packets: the thread woken
    /// late by more than clause 7.5's limit (2.125, 17 and 17 ms) and less
    /// than the 100 ms stall. With the burst every packet goes; without
    /// it none goes later than the limit, those later are skipped with
    /// their sequence numbers, and those within it are still sent.
    #[test]
    fn a_late_wake_is_a_burst_or_keeps_the_limit() {
        for (frames, late, limit, packet) in [
            (6, 10_000_000, 2_125_000, 125_000),
            (48, 40_000_000, 17_000_000, 1_000_000),
            (192, 40_000_000, 17_000_000, 4_000_000),
        ] {
            // SMPTE ST 2110-31 5.6 asks the same of AM824.
            // It has no packets of 4 ms.
            let encodings = [Encoding::L24, Encoding::Am824];
            for encoding in encodings.into_iter().take(if frames > 48 { 1 } else { 2 }) {
                for (late_burst, stepped) in [(true, false), (false, false), (false, true)] {
                    let timing = (frames, late, limit, packet);
                    late_wake(encoding, timing, late_burst, stepped);
                }
            }
        }
    }

    /// By default a packet whose thread is woken later than 100 ms after its
    /// wait has gone too far to stop: it is sent, and the next call rejoins
    /// the present, as before `late_burst` was there.
    #[test]
    fn with_the_burst_a_wake_past_the_stall_limit_sends_its_packet_then_rejoins() {
        let group = Ipv4Addr::new(239, 69, 253, 54);
        let mut config = SendConfig::new("very late wake", 2);
        config.destination = Some(group);
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        session.set_wait_for_test(|due| {
            net::sleep_until(due + VERY_LATE_NS.swap(0, Ordering::SeqCst))
        });
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        while session.send_next(&mut tone).resynced {}
        VERY_LATE_NS.store(150_000_000, Ordering::SeqCst);
        let sent = session.send_next(&mut tone);
        assert!(!sent.resynced && sent.late_ns >= 150_000_000, "{sent:?}");
        assert!(session.send_next(&mut tone).resynced);
    }

    /// For the test above, as [`WAKE_LATE_NS`] is for its own.
    static VERY_LATE_NS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    fn late_wake(
        encoding: Encoding,
        (frames, late, limit, packet): (u32, i64, i64, i64),
        late_burst: bool,
        stepped: bool,
    ) {
        let group = Ipv4Addr::new(239, 69, 253, 53);
        let mut config = SendConfig::new("late wake", 2);
        assert!(config.late_burst, "the default");
        config.destination = Some(group);
        config.encoding = encoding;
        config.frames_per_packet = frames;
        config.late_burst = late_burst;
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        session.set_wait_for_test(woken_late);
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        while session.send_next(&mut tone).resynced {}
        let (sequence, timestamp) = last_header(&session);
        let before = session.stalled_packets();
        if stepped {
            // Late when it comes to the packet, not after its wait.
            session.model.ptp_ref += late;
        } else {
            WAKE_LATE_NS.store(late, Ordering::SeqCst);
        }
        let first = session.send_next(&mut tone);
        assert_eq!(first.resynced, !late_burst, "{first:?}");
        let mut sent = first;
        while sent.resynced {
            sent = session.send_next(&mut tone);
        }
        let (after_sequence, after_timestamp) = last_header(&session);
        let packets = after_timestamp.wrapping_sub(timestamp) / frames;
        assert_eq!(
            u32::from(after_sequence.wrapping_sub(sequence)),
            packets,
            "sequence and timestamp keep step"
        );
        let skipped = session.stalled_packets() - before;
        assert_eq!(skipped, u64::from(packets) - 1);
        if late_burst {
            assert_eq!(skipped, 0);
            assert!(sent.late_ns >= late, "{sent:?}");
            return;
        }
        assert!(session.stalls() >= 1);
        // What goes next is still late, by nearly three quarters of the
        // limit: a quarter of it is left for the next wake, no more given up.
        assert!(skipped as i64 >= (late - limit) / packet - 1, "{skipped}");
        let most = limit / 4 * 3;
        assert!(
            (most - 2 * packet - 1_000..=most + limit / 8).contains(&sent.late_ns),
            "{sent:?}"
        );
        for _ in 0..100 {
            let sent = session.send_next(&mut tone);
            assert!(sent.resynced || sent.late_ns <= limit, "{sent:?}");
        }
    }

    /// AES67-2023 7.5: the time is looked at again as the packet leaves, so
    /// a source that takes 10 ms over a 125 us packet has it skipped, with
    /// its number, not sent past the limit. With the burst it goes.
    #[test]
    fn a_packet_held_up_while_it_is_made_keeps_the_limit() {
        struct Slow(Tone, i64);
        impl PacketSource for Slow {
            fn fill(&mut self, at: i64, m: &ClockModel, c: &MediaClock, out: &mut [f32]) -> i64 {
                net::sleep_until(local_now_ns() + std::mem::take(&mut self.1));
                self.0.fill(at, m, c, out)
            }
        }
        for late_burst in [true, false] {
            let group = Ipv4Addr::new(239, 69, 253, 55);
            let mut config = SendConfig::new("slow source", 2);
            config.destination = Some(group);
            config.frames_per_packet = 6;
            config.late_burst = late_burst;
            let _member = member_on(Ipv4Addr::LOCALHOST, group);
            let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
            let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
            let mut source = Slow(Tone::new(1000.0, -20.0, SAMPLE_RATE, 2), 0);
            while session.send_next(&mut source).resynced {}
            let (sequence, timestamp) = last_header(&session);
            let (sent, stalled) = (session.sent(), session.stalled_packets());
            source.1 = 10_000_000;
            let held = session.send_next(&mut source);
            assert_eq!(held.resynced, !late_burst, "{held:?}");
            assert_eq!(session.sent() - sent, u64::from(late_burst));
            while session.send_next(&mut source).resynced {}
            let (after_sequence, after_timestamp) = last_header(&session);
            let packets = after_timestamp.wrapping_sub(timestamp) / 6;
            assert_eq!(u32::from(after_sequence.wrapping_sub(sequence)), packets);
            if !late_burst {
                let skipped = session.stalled_packets() - stalled;
                assert_eq!(skipped, u64::from(packets) - 1);
                assert!(skipped > 50, "{skipped}");
            }
        }
    }

    /// ST 2110-10 6.3: a packet as large as the interface takes goes, one
    /// byte more does not, and what to do instead does fit.
    #[test]
    fn a_stream_too_large_for_its_interface_says_what_would_fit() {
        let stream = |encoding, channels, frames_per_packet| StreamInfo {
            name: "mtu".into(),
            origin: Ipv4Addr::LOCALHOST,
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 1, 1),
            port: 5004,
            ttl: 1,
            payload_type: 97,
            encoding,
            sample_rate: 48_000,
            channels,
            frames_per_packet,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        };
        let check = |s: &StreamInfo, mtu| TooLarge::check(s, "wg0".into(), mtu);
        // 40 bytes of headers and 8 x 48 x 3 of audio.
        let eight = stream(Encoding::L24, 8, 48);
        assert_eq!(check(&eight, 1_192), None);
        let why = check(&eight, 1_191).unwrap();
        assert_eq!((why.packet, why.mtu, why.channels), (1_192, 1_191, 7));
        assert_eq!(
            why.to_string(),
            "the stream's packets are 1192 bytes and interface wg0 takes 1191 (its MTU): \
             give it a shorter packet time, or at most 7 channels"
        );
        assert_eq!(check(&stream(Encoding::L24, why.channels, 48), 1_191), None);
        // 125 us is the shortest: fewer channels only; AM824 in pairs.
        let why = check(&stream(Encoding::L24, 80, 6), 1_420).unwrap();
        assert!(why.to_string().ends_with(": give it at most 76 channels"));
        assert_eq!(
            check(&stream(Encoding::Am824, 60, 6), 1_420)
                .unwrap()
                .channels,
            56
        );
        assert!(check(&stream(Encoding::L24, 1, 192), 576)
            .unwrap()
            .to_string()
            .ends_with(": give it a shorter packet time"));
    }

    /// A stall longer than the sequence space (65,536 packet times; 70 s
    /// at 1 ms packets here, faked by moving the clock model's time on
    /// instead of sleeping): the sequence still advances by the packets
    /// skipped, modulo 2^16, so sequence and timestamp keep the same
    /// relation as before the stall, and every skipped packet is counted.
    #[test]
    fn a_stall_longer_than_the_sequence_space_still_keeps_sequence_and_timestamp_in_step() {
        let mut config = SendConfig::new("long stall test", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 253, 52));
        let _member = member_on(Ipv4Addr::LOCALHOST, Ipv4Addr::new(239, 69, 253, 52));
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        for _ in 0..20 {
            session.send_next(&mut tone);
        }
        assert_eq!(session.stalled_packets(), 0);
        let (sequence, timestamp) = last_header(&session);
        // The fake clock: 70 s pass in an instant.
        session.model.ptp_ref += 70_000_000_000;
        assert!(
            session.send_next(&mut tone).resynced,
            "rejoined the present"
        );
        let sent = session.send_next(&mut tone);
        assert!(!sent.resynced && !sent.failed, "{sent:?}");
        let (after_sequence, after_timestamp) = last_header(&session);
        let packets = u64::from(after_timestamp.wrapping_sub(timestamp) / FRAMES as u32);
        // 70 s of the fake clock, plus the real time the test itself takes
        // to get here: a slow runner, or a coarse system timer (about
        // 16 ms on Windows), adds a few tens of packet times.
        assert!(
            (70_000..70_200).contains(&packets),
            "{packets} packet times skipped"
        );
        assert_eq!(
            u64::from(after_sequence.wrapping_sub(sequence)),
            packets % 65_536,
            "the sequence number keeps step with the timestamp"
        );
        assert_eq!(session.stalled_packets(), packets - 1);
    }

    /// Audio that says which media frame it is, and which frame was asked
    /// for last. Stamped `behind` frames before its place.
    struct Placed {
        channels: usize,
        behind: i64,
        asked: i64,
    }

    impl PacketSource for Placed {
        fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, out: &mut [f32]) -> i64 {
            self.asked = frame;
            for (n, row) in out.chunks_exact_mut(self.channels).enumerate() {
                for (channel, s) in row.iter_mut().enumerate() {
                    let n = (frame + n as i64).rem_euclid(4_001) * 8 + channel as i64;
                    *s = n as f32 / 32_768.0;
                }
            }
            frame - self.behind
        }
    }

    fn placed(channels: usize) -> Placed {
        Placed {
            channels,
            behind: 0,
            asked: 0,
        }
    }

    const LINE: u32 = 0x5a17_0003;

    /// The PTP time `packets` packets of `frames` before the 32-bit
    /// timestamps of a stream at `rate` come round, some time in 2026.
    fn before_the_wrap(rate: u32, frames: i64, packets: i64) -> i64 {
        let media = MediaClock {
            sample_rate: rate,
            offset: 0,
        };
        let turns = media.frame(1_797_000_000_000_000_000) >> 32;
        media.ptp_ns((turns << 32) - packets * frames)
    }

    /// Sends the next packet, calling again after a resync, and checks its
    /// header against the media frame it is for.
    fn next_numbered(session: &mut SendSession, source: &mut Placed) -> i64 {
        while session.send_next(source).resynced {}
        let frame = source.asked;
        assert_eq!(frame % session.frames, 0, "every sender cuts alike");
        let packet = crate::proto::rtp::RtpPacket::parse(&session.packet).unwrap();
        assert_eq!(packet.header.ssrc, LINE);
        assert_eq!(packet.header.timestamp, (frame - source.behind) as u32);
        let number = (i128::from(frame) / i128::from(session.frames)) % 65_536;
        assert_eq!(i128::from(packet.header.sequence), number, "frame {frame}");
        frame
    }

    /// Two computers that send one stream make the same packets, whatever
    /// the format, each by its own reading of the time, also as the 32-bit
    /// timestamps come round (where a number taken from them would jump:
    /// 2^32 is no whole number of packets of 48).
    #[test]
    fn numbered_from_the_clock_two_senders_make_the_same_packets_byte_for_byte() {
        let group = Ipv4Addr::new(239, 69, 253, 61);
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let other = match cfg!(target_os = "linux") {
            true => Ipv4Addr::new(127, 0, 0, 2),
            false => Ipv4Addr::LOCALHOST,
        };
        for (rate, encoding, frames) in [
            (48_000, Encoding::L24, 48),
            (48_000, Encoding::Am824, 48),
            (48_000, Encoding::L16, 6),
            (44_100, Encoding::L24, 48),
            (96_000, Encoding::L24, 96),
            (96_000, Encoding::F32, 12),
        ] {
            // 100 ms before the wrap at least: a busy computer takes a while
            // to open both, and one busier still has another try, from
            // further before it.
            let lead = (rate as usize / 10 / frames as usize).max(60);
            let compared = [lead, 5 * lead, 20 * lead].into_iter().any(|lead| {
                let start = before_the_wrap(rate, frames, lead as _);
                let now = local_now_ns();
                // The other computer's clock reads 40 us on, and drifts.
                let models = [
                    ClockModel::fixed(now, start),
                    ClockModel {
                        local_ref: now,
                        ptp_ref: start + 40_000,
                        drift: 30e-6,
                    },
                ];
                let mut sessions = [(Ipv4Addr::LOCALHOST, 0), (other, 1)].map(|(from, n)| {
                    let mut config = SendConfig::new(format!("computer {n}"), 2);
                    config.destination = Some(group);
                    config.sample_rate = rate;
                    config.encoding = encoding;
                    config.frames_per_packet = frames as u32;
                    config.numbered = Some(LINE);
                    SendSession::open(from, config, None, models[n]).unwrap()
                });
                let mut made: [HashMap<i64, Vec<u8>>; 2] = Default::default();
                for _ in 0..lead + 140 {
                    for (session, made) in sessions.iter_mut().zip(&mut made) {
                        let frame = next_numbered(session, &mut placed(2));
                        made.insert(frame, session.packet.clone());
                    }
                }
                let [first, second] = &made;
                for (frame, packet) in first {
                    if let Some(same) = second.get(frame) {
                        assert_eq!(packet, same, "frame {frame} at {rate}, {encoding:?}");
                    }
                }
                let both = first.keys().filter(|f| second.contains_key(f));
                let turns: std::collections::HashSet<i64> = both.clone().map(|f| f >> 32).collect();
                turns.len() == 2 && both.count() > 100
            });
            assert!(compared, "100 packets of both, about the wrap, at {rate}");
        }
    }

    /// A numbered stream closed and opened again is the same stream going
    /// on: the numbers have moved on by the packets between.
    #[test]
    fn a_numbered_stream_opened_again_goes_on_in_step() {
        let group = Ipv4Addr::new(239, 69, 253, 62);
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let model = ClockModel::fixed(local_now_ns(), before_the_wrap(48_000, 48, 30));
        let mut tracker = Vec::new();
        for _ in 0..2 {
            let mut config = SendConfig::new("opened again", 2);
            config.destination = Some(group);
            config.numbered = Some(LINE);
            let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
            for _ in 0..20 {
                next_numbered(&mut session, &mut placed(2));
                tracker.push(last_header(&session));
            }
        }
        let [(before, at), (after, then)] = [tracker[19], tracker[20]];
        let packets = then.wrapping_sub(at) / FRAMES as u32;
        assert!(packets > 1);
        assert_eq!(u32::from(after.wrapping_sub(before)), packets);
    }

    /// Whatever the clock does, number and timestamp stay in step: a step
    /// either way, small or large, a stall, and a source that stamps its
    /// audio with an earlier time.
    #[test]
    fn a_numbered_stream_follows_its_clock_wherever_it_goes() {
        let group = Ipv4Addr::new(239, 69, 253, 63);
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        for late_burst in [true, false] {
            let mut config = SendConfig::new("clock leaps", 2);
            config.destination = Some(group);
            config.numbered = Some(LINE);
            config.late_burst = late_burst;
            let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
            let mut source = placed(2);
            source.behind = 1_200;
            for step_ms in [
                0,
                40,
                -40,
                700,
                -700,
                70_000,
                -90_000,
                90_000_000,
                -100_000_000,
            ] {
                let before = next_numbered(&mut session, &mut source);
                session.model.ptp_ref += step_ms * 1_000_000;
                let after = next_numbered(&mut session, &mut source);
                if step_ms.abs() > 100 {
                    let moved = (after - before) / 48 - step_ms;
                    // It may have been up to 100 ms from its time before.
                    assert!((-100..200).contains(&moved), "{step_ms} ms: {moved}");
                }
                for _ in 0..5 {
                    next_numbered(&mut session, &mut source);
                }
            }
            std::thread::sleep(Duration::from_millis(150));
            next_numbered(&mut session, &mut source);
        }
    }

    /// A packet its source leaves out is a hole in the stream, where the
    /// packet would have been: its number passes, and nothing arrives. The
    /// stream is announced all the same.
    #[test]
    fn a_packet_left_out_is_a_hole_with_its_number() {
        struct Holed(Placed, u32);
        impl PacketSource for Holed {
            fn fill(
                &mut self,
                frame: i64,
                model: &ClockModel,
                media: &MediaClock,
                out: &mut [f32],
            ) -> i64 {
                self.1 += 1;
                self.0.fill(frame, model, media, out)
            }
            fn left_out(&self) -> bool {
                self.1.is_multiple_of(3) || self.1 == 1
            }
        }
        let group = Ipv4Addr::new(239, 69, 253, 65);
        for numbered in [Some(LINE), None] {
            let member = member_on(Ipv4Addr::LOCALHOST, group);
            member
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
            let mut config = SendConfig::new("holes", 2);
            config.destination = Some(group);
            config.numbered = numbered;
            let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
            let mut source = Holed(placed(2), 0);
            let (mut sent, mut holes) = (Vec::new(), 0);
            for _ in 0..60 {
                let made = session.send_next(&mut source);
                assert!(!made.failed);
                if made.resynced {
                    continue;
                }
                holes += u64::from(made.left_out);
                if !made.left_out {
                    sent.push(last_header(&session));
                }
            }
            assert!(holes >= 10, "{holes}");
            assert_eq!(session.counts().left_out, holes);
            assert_eq!(session.counts().packets, sent.len() as u64);
            assert_eq!(session.announced(), 1);
            let mut buffer = [0u8; 2_000];
            for (sequence, timestamp) in &sent {
                let bytes = member.recv(&mut buffer).expect("each one sent arrives");
                let packet = crate::proto::rtp::RtpPacket::parse(&buffer[..bytes]).unwrap();
                let header = (packet.header.sequence, packet.header.timestamp);
                assert_eq!(header, (*sequence, *timestamp));
            }
            for pair in sent.windows(2) {
                let packets = pair[1].1.wrapping_sub(pair[0].1) / FRAMES as u32;
                assert_eq!(u32::from(pair[1].0.wrapping_sub(pair[0].0)), packets);
            }
        }
    }

    /// A line two computers send alike, each from its own receive of one
    /// source, each missing other packets of it: what both send is the same
    /// to the bit, and what one lacks the other has.
    #[test]
    fn two_relays_of_one_source_send_one_line_and_fill_each_others_holes() {
        use crate::anchor::AnchorWriter;
        use crate::relay::{relay, RelaySource, Tap};
        use crate::ring::{ring, RingWriter};
        const SHIFT: i64 = 144;
        const OFFSET: u32 = 0x9abc_def0;
        /// The audio of the source at each of its media frames.
        fn source(frame: i64) -> f32 {
            (frame.rem_euclid(1_000_003) * 8 + 1) as f32 / 8_388_608.0
        }
        struct Computer {
            /// Which packets it doesn't receive: these, of every 16.
            misses: [i64; 2],
            received: RingWriter,
            until: Option<i64>,
            relay: RelaySource,
            asked: i64,
        }
        impl PacketSource for Computer {
            fn fill(
                &mut self,
                frame: i64,
                model: &ClockModel,
                media: &MediaClock,
                out: &mut [f32],
            ) -> i64 {
                // Its packets start 5 frames off ours.
                let last = (frame - SHIFT).div_euclid(48) + 1;
                for n in self.until.unwrap_or(last - 4)..=last {
                    if !self.misses.contains(&n.rem_euclid(16)) {
                        let audio: Vec<f32> = (0..48).map(|i| source(n * 48 + 5 + i)).collect();
                        let at = ((n * 48 + 5) as u32).wrapping_add(OFFSET);
                        self.received.put(at, &audio);
                    }
                }
                self.until = Some(last + 1);
                self.asked = frame;
                self.relay.fill(frame, model, media, out)
            }
            fn left_out(&self) -> bool {
                self.relay.left_out()
            }
        }
        let group = Ipv4Addr::new(239, 69, 253, 66);
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let start = before_the_wrap(48_000, 48, 150);
        let now = local_now_ns();
        let mut computers = [([3, 4], 0), ([8, 11], 30_000)].map(|(misses, ahead)| {
            let (received, reader) = ring(1, 4_096);
            let anchor = AnchorWriter::new(OFFSET);
            let (relay, control) = relay(1, SHIFT as u32).unwrap();
            control.leave_out_holes(true);
            control
                .set(vec![Some(Tap::of_ring_for_test(
                    reader,
                    anchor.reader(),
                    0,
                ))])
                .unwrap();
            let mut config = SendConfig::new("line 3", 1);
            config.destination = Some(group);
            config.numbered = Some(LINE);
            let model = ClockModel::fixed(now, start + ahead);
            let session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
            let computer = Computer {
                misses,
                received,
                until: None,
                relay,
                asked: 0,
            };
            (session, computer, (anchor, control))
        });
        let mut sent: [HashMap<i64, Option<Vec<u8>>>; 2] = Default::default();
        for _ in 0..400 {
            for ((session, computer, _), sent) in computers.iter_mut().zip(&mut sent) {
                let made = session.send_next(computer);
                if !made.resynced {
                    let packet = (!made.left_out).then(|| session.packet.clone());
                    sent.insert(computer.asked, packet);
                }
            }
        }
        let [first, second] = &sent;
        let mut frames: Vec<i64> = first.keys().copied().collect();
        frames.retain(|f| second.contains_key(f));
        frames.sort_unstable();
        // Past the fade in of each.
        let (mut alike, mut filled) = (0, 0);
        for frame in &frames[4..] {
            let packet = match (&first[frame], &second[frame]) {
                (Some(one), Some(other)) => {
                    assert_eq!(one, other, "frame {frame}");
                    alike += 1;
                    one
                }
                (Some(one), None) | (None, Some(one)) => {
                    filled += 1;
                    one
                }
                (None, None) => panic!("a hole in both at frame {frame}"),
            };
            let audio: Vec<f32> = (0..48).map(|i| source(frame - SHIFT + i)).collect();
            let mut payload = [0u8; 48 * 3];
            let _ = crate::proto::pcm::encode_f32_counted(Encoding::L24, &audio, &mut payload);
            assert_eq!(packet[RTP_HEADER_LEN..], payload, "frame {frame}");
        }
        assert!(alike > 100 && filled > 50, "{alike} alike, {filled} filled");
    }

    /// A stream that isn't numbered from the clock is as it always was: an
    /// identity of its own each time, and after a step back the next number.
    #[test]
    fn a_stream_not_numbered_counts_up_from_a_number_of_its_own() {
        let group = Ipv4Addr::new(239, 69, 253, 64);
        let _member = member_on(Ipv4Addr::LOCALHOST, group);
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut identities = Vec::new();
        for _ in 0..2 {
            let mut config = SendConfig::new("as ever", 2);
            config.destination = Some(group);
            let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
            session.send_next(&mut placed(2));
            let packet = crate::proto::rtp::RtpPacket::parse(&session.packet).unwrap();
            identities.push(packet.header.ssrc);
            let (mut sequence, _) = last_header(&session);
            for n in 0..20 {
                if n == 10 {
                    session.model.ptp_ref -= 700_000_000;
                }
                let stalled = session.stalled_packets();
                while session.send_next(&mut placed(2)).resynced {}
                let skipped = (session.stalled_packets() - stalled) as u16;
                sequence = sequence.wrapping_add(1).wrapping_add(skipped);
                assert_eq!(last_header(&session).0, sequence);
            }
        }
        assert_ne!(identities[0], identities[1]);
    }

    /// One send that fails as from a gone interface (`ENETUNREACH` from a
    /// routing blip, say) is a failed packet only: the stream is not taken
    /// to be away and its announcements do not start again. Two in a row
    /// are.
    #[test]
    fn one_send_failing_as_gone_is_not_away_and_two_in_a_row_are() {
        let mut config = SendConfig::new("gone sends", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 250, 82));
        let _member = member_on(Ipv4Addr::LOCALHOST, Ipv4Addr::new(239, 69, 250, 82));
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        for _ in 0..3 {
            assert!(!session.send_next(&mut tone).failed);
        }
        let next_sap = session.next_sap;
        session.fail_for_tests = 1;
        assert!(session.send_next(&mut tone).failed);
        assert!(!session.interface_away());
        assert!(!session.send_next(&mut tone).failed);
        assert_eq!((session.away_times(), session.away_packets()), (0, 0));
        assert_eq!(session.next_sap, next_sap, "the schedule is kept");

        session.fail_for_tests = 3;
        assert!(session.send_next(&mut tone).failed);
        assert!(!session.interface_away());
        assert!(session.send_next(&mut tone).failed);
        assert!(session.interface_away(), "two in a row");
        assert!(session.send_next(&mut tone).failed);
        assert_eq!((session.away_times(), session.away_packets()), (1, 3));
        assert!(!session.send_next(&mut tone).failed);
        assert!(!session.interface_away());
        assert_eq!(session.away_times(), 1);
    }

    /// Sends that fail, whatever the error, for a second have the sockets
    /// opened again even when not away, and again after 1, 2, 4 s while
    /// they still fail; away, at the first look that finds the address. A
    /// send that works starts it all afresh. On a made-up clock.
    #[test]
    fn failing_sends_open_the_sockets_again_at_once_then_after_one_two_four_seconds() {
        const S: i64 = 1_000_000_000;
        let mut config = SendConfig::new("failing sends", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 250, 86));
        let _member = member_on(Ipv4Addr::LOCALHOST, Ipv4Addr::new(239, 69, 250, 86));
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
        let t = 100 * S;
        session.recover(t);
        session.recover(t + S - 1);
        assert_eq!(session.reopen_attempts(), 0, "not before a second");
        session.recover(t + S);
        assert_eq!(session.reopen_attempts(), 1, "after a second");
        assert_eq!(session.reopen_failures(), 0, "loopback opens");
        let mut tried_at = vec![t + S];
        let mut now = t + S;
        while tried_at.len() < 4 {
            now += S / 10;
            let attempts = session.reopen_attempts();
            session.recover(now);
            if session.reopen_attempts() > attempts {
                tried_at.push(now);
            }
        }
        let gaps: Vec<i64> = tried_at
            .windows(2)
            .map(|w| (w[1] - w[0]) / (S / 10))
            .collect();
        assert_eq!(gaps, [10, 20, 40]);

        // A send works: afresh. Away now: the address found at the first
        // look, then the old sockets have a second before a reopen.
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        while session.send_next(&mut tone).resynced {}
        assert!(session.legs[0].failing_since.is_none() && !session.legs[0].retry.waiting());
        session.legs[0].away = true;
        session.recover(now);
        session.recover(now + S - 1);
        assert_eq!(session.reopen_attempts(), 4, "the old sockets first");
        session.recover(now + S);
        assert_eq!(session.reopen_attempts(), 5, "then opened again");
    }

    static RECORDING_IN_WAIT: sleep::SleepMonitor = sleep::SleepMonitor::new();
    static RECORD_IN_NEXT_WAIT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn waiting_while_recorded(until: i64) {
        net::sleep_until(until);
        if RECORD_IN_NEXT_WAIT.swap(false, Ordering::SeqCst) {
            RECORDING_IN_WAIT.recording_for_test(true);
        }
    }

    /// The sleep reviewer's case: another thread has begun to record a
    /// sleep (its baseline moved, its count not yet) as the packet is
    /// about to leave. The packet is held, not sent from before the sleep.
    #[test]
    fn a_sleep_being_recorded_as_a_packet_leaves_holds_it() {
        let interface = crate::env_alias::var("ANYWAY_STREAM_TEST_INTERFACE")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(Ipv4Addr::LOCALHOST);
        let mut config = SendConfig::new("sleep being recorded", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 250, 80));
        let _member = member_on(interface, Ipv4Addr::new(239, 69, 250, 80));
        let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
        let mut session = SendSession::open(interface, config, None, model).unwrap();
        session.set_monitor_for_test(&RECORDING_IN_WAIT);
        session.set_wait_for_test(waiting_while_recorded);
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        for _ in 0..3 {
            assert!(!session.send_next(&mut tone).resynced);
        }
        let sent = session.sent();
        RECORD_IN_NEXT_WAIT.store(true, Ordering::SeqCst);
        assert!(session.send_next(&mut tone).resynced);
        assert_eq!(session.sent(), sent);
        // Still being recorded: held at the start of the call too.
        assert!(session.send_next(&mut tone).resynced);
        assert_eq!(session.sent(), sent);
        RECORDING_IN_WAIT.recording_for_test(false);
        assert!(!session.send_next(&mut tone).resynced);
        assert_eq!(session.sent(), sent + 1);
    }

    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    fn ptp_stream(grandmaster: u8, version: u64) -> StreamInfo {
        StreamInfo {
            name: "Announcement test".to_string(),
            origin: Ipv4Addr::new(192, 0, 2, 130),
            session_id: 77,
            session_version: version,
            destination: Ipv4Addr::new(239, 69, 250, 12),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: SAMPLE_RATE,
            channels: 2,
            frames_per_packet: FRAMES_PER_PACKET,
            ref_clock: RefClock::Ptp {
                grandmaster: ClockIdentity([grandmaster; 8]),
                domain: 0,
            },
            media_clock_offset: Some(0),
            source: None,
        }
    }

    #[test]
    fn an_announcement_is_the_packet_the_allocating_way_writes() {
        let stream = ptp_stream(1, 1_800_000_000);
        let announcement = Announcement::new(stream.origin, stream.clone());
        let sdp = stream.to_sdp();
        assert_eq!(
            announcement.packet(),
            sap::write(false, sap::id_hash(&sdp), stream.origin, &sdp)
        );
        assert_eq!(announcement.hash, sap::id_hash(&sdp));
    }

    /// Two open streams of a process never have one hash, though their
    /// descriptions would give them the same, and a hash is free again once
    /// its stream is gone.
    #[test]
    fn two_open_streams_never_share_a_hash() {
        static SHARED: Hashes = Hashes::new();
        let mut seen = HashMap::new();
        let (one, two, own) = (0u64..)
            .find_map(|id| {
                let mut stream = ptp_stream(1, 5);
                stream.session_id = id;
                let hash = sap::id_hash(&stream.to_sdp());
                let other = seen.insert(hash, stream.clone())?;
                Some((other, stream, hash))
            })
            .unwrap();
        let open = |stream: &StreamInfo| {
            let mut announcement = Announcement::new(stream.origin, stream.clone());
            announcement.share(&SHARED);
            announcement
        };
        let (mut first, second) = (open(&one), open(&two));
        assert_eq!(first.hash, own);
        assert_ne!(second.hash, own);
        // The packet says it, and carries the description as it is.
        assert_eq!(
            second.packet(),
            sap::write(false, second.hash, two.origin, &two.to_sdp())
        );
        // A new version leaves its old hash free.
        assert!(first.follow_grandmaster(ClockIdentity([2; 8]), &AtomicU64::new(0)));
        assert_ne!(first.hash, own);
        let third = open(&one);
        assert_eq!(third.hash, own);
        // Not freed: held by the third now.
        drop(first);
        assert_ne!(open(&two).hash, own);
        drop((second, third));
        assert!(SHARED.0.iter().all(|w| w.load(Ordering::Relaxed) == 0));

        // Past the end it goes on at 1: never 0.
        assert_eq!(SHARED.take(u16::MAX), u16::MAX);
        assert_eq!(SHARED.take(u16::MAX), 1);
    }

    #[test]
    fn a_withdrawal_is_the_same_packet_marked_a_deletion() {
        let stream = ptp_stream(1, 5);
        let mut announcement = Announcement::new(stream.origin, stream.clone());
        let sdp = stream.to_sdp();
        let mut sent = Vec::new();
        announcement.withdrawal(|packet| sent = packet.to_vec());
        assert_eq!(
            sent,
            sap::write(true, sap::id_hash(&sdp), stream.origin, &sdp)
        );
        // And it is an announcement again.
        assert_eq!(
            announcement.packet(),
            sap::write(false, sap::id_hash(&sdp), stream.origin, &sdp)
        );
    }

    #[test]
    fn a_new_grandmaster_is_a_new_version_with_a_new_hash() {
        let stream = ptp_stream(1, 41);
        let mut announcement = Announcement::new(stream.origin, stream);
        let (before, hash) = (announcement.packet().to_vec(), announcement.hash);

        // The one named already: nothing changes.
        assert!(!announcement.follow_grandmaster(ClockIdentity([1; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.packet(), before);
        assert_eq!(announcement.stream.session_version, 41);

        assert!(announcement.follow_grandmaster(ClockIdentity([2; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.stream.session_version, 42);
        assert_ne!(announcement.hash, hash);
        let sdp = announcement.stream.to_sdp();
        assert!(sdp.contains("o=- 77 42 IN IP4 192.0.2.130\r\n"), "{sdp}");
        assert!(sdp.contains("02-02-02-02-02-02-02-02"), "{sdp}");
        assert_eq!(announcement.packet()[sap::HEADER_LEN..], *sdp.as_bytes());
        assert_eq!(announcement.hash, sap::id_hash(&sdp));
    }

    /// ST 2110-10 clause 8.2 with AES67-2018 clause 8.2: a grandmaster
    /// whose time is traceable is still named, with its domain, and the
    /// traceable line follows; when it no longer is, the traceable line
    /// goes. Each change, and each new grandmaster, is a new version.
    #[test]
    fn traceable_time_is_said_after_the_named_grandmaster_and_dropped_when_it_ends() {
        let mut stream = ptp_stream(1, 41);
        stream.ref_clock = RefClock::Ptp {
            grandmaster: ClockIdentity([1; 8]),
            domain: 127,
        };
        let mut announcement = Announcement::new(stream.origin, stream);
        let record = AtomicU64::new(0);
        // Not traceable, the same grandmaster: nothing.
        assert!(!announcement.follow_clock(ClockIdentity([1; 8]), false, &record));
        assert_eq!(announcement.stream.session_version, 41);

        assert!(announcement.follow_clock(ClockIdentity([1; 8]), true, &record));
        assert_eq!(announcement.stream.session_version, 42);
        let sdp = std::str::from_utf8(&announcement.packet()[sap::HEADER_LEN..]).unwrap();
        assert!(
            sdp.contains(
                "a=ts-refclk:ptp=IEEE1588-2008:01-01-01-01-01-01-01-01:127\r\n\
                 a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n"
            ),
            "named, then traceable"
        );
        // The same again: nothing.
        assert!(!announcement.follow_clock(ClockIdentity([1; 8]), true, &record));
        assert_eq!(announcement.stream.session_version, 42);

        // Another traceable grandmaster: named, a new version.
        assert!(announcement.follow_clock(ClockIdentity([2; 8]), true, &record));
        assert_eq!(announcement.stream.session_version, 43);
        let sdp = std::str::from_utf8(&announcement.packet()[sap::HEADER_LEN..]).unwrap();
        assert!(
            sdp.contains("02-02-02-02-02-02-02-02:127\r\n"),
            "the new one named"
        );
        assert!(sdp.contains(":traceable\r\n"), "still traceable");

        // No longer traceable: the traceable line goes.
        assert!(announcement.follow_clock(ClockIdentity([2; 8]), false, &record));
        assert_eq!(announcement.stream.session_version, 44);
        assert_eq!(
            announcement.stream.ref_clock,
            RefClock::Ptp {
                grandmaster: ClockIdentity([2; 8]),
                domain: 127
            }
        );
        let sdp = std::str::from_utf8(&announcement.packet()[sap::HEADER_LEN..]).unwrap();
        assert!(sdp.contains("02-02-02-02-02-02-02-02:127\r\n"), "named");
        assert!(!sdp.contains("traceable"), "no longer traceable");
        assert_eq!(announcement.overflows, 0);
    }

    #[test]
    fn a_free_running_stream_is_never_described_as_traceable() {
        let mut stream = ptp_stream(1, 3);
        stream.ref_clock = RefClock::Local;
        let mut announcement = Announcement::new(stream.origin, stream);
        announcement.traceable_from_the_start();
        assert!(!announcement.follow_clock(ClockIdentity([2; 8]), true, &AtomicU64::new(0)));
        assert_eq!(announcement.stream.ref_clock, RefClock::Local);
        assert_eq!(announcement.stream.session_version, 3);
    }

    /// Opened under a traceable grandmaster: described as traceable before
    /// its first announcement, at the version it opened with, on both
    /// legs; and the changes after allocate nothing.
    #[test]
    fn a_stream_opened_under_traceable_time_says_so_on_every_leg_without_allocating() {
        use counting::{COUNTING, EVENTS};
        let (stream, legs) = two_leg_stream(1, 41);
        let mut announcement = Announcement::described(
            stream.origin,
            stream,
            Some(legs),
            FormatParameters::default(),
            None,
        );
        announcement.traceable_from_the_start();
        assert_eq!(announcement.stream.session_version, 41);
        let sdp = std::str::from_utf8(&announcement.packet()[sap::HEADER_LEN..]).unwrap();
        assert_eq!(
            sdp.matches("a=ts-refclk:ptp=IEEE1588-2008:traceable")
                .count(),
            2,
            "one traceable line a leg"
        );
        assert_eq!(sdp.matches("a=ts-refclk:").count(), 4, "and one named");
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        let record = AtomicU64::new(0);
        for n in 2..=51u8 {
            assert!(announcement.follow_clock(ClockIdentity([n; 8]), false, &record));
            assert!(announcement.follow_clock(ClockIdentity([n; 8]), true, &record));
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0, "no allocation");
        for leg in announcement.legs.as_ref().unwrap().streams() {
            assert_eq!(
                leg.ref_clock,
                RefClock::Ptp {
                    grandmaster: ClockIdentity([51; 8]),
                    domain: 0
                }
            );
            assert_eq!(leg.session_version, 141);
        }
        assert!(announcement.traceable);
        assert!(announcement.follow_clock(ClockIdentity([9; 8]), false, &record));
        let sdp = std::str::from_utf8(&announcement.packet()[sap::HEADER_LEN..]).unwrap();
        assert!(!sdp.contains("traceable"), "traceable no longer said");
        for leg in announcement.legs.as_ref().unwrap().streams() {
            assert_eq!(
                leg.ref_clock,
                RefClock::Ptp {
                    grandmaster: ClockIdentity([9; 8]),
                    domain: 0
                }
            );
        }
        assert_eq!(announcement.overflows, 0);
    }

    #[test]
    fn traceable_is_described_only_when_the_grandmaster_qualifies_and_naming_is_not_asked() {
        let mut quality = crate::follower::GrandmasterQuality::of(
            &crate::proto::ptp::Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1: 128,
                clock_class: 6,
                clock_accuracy: 0x21,
                variance: 0x4e5d,
                priority2: 128,
                grandmaster: ClockIdentity([1; 8]),
                steps_removed: 0,
                time_source: 0x20,
            },
            0x0018, // ptpTimescale, timeTraceable
        );
        assert!(describe_traceable(Some(quality), false));
        assert!(!describe_traceable(Some(quality), true), "named when asked");
        assert!(!describe_traceable(None, false), "no leader followed");
        quality.clock_accuracy = 0xfe;
        assert!(!describe_traceable(Some(quality), false));
    }

    /// SMPTE ST 2110-30 clause 6.2.2 and ST 2110-10 clause 8.7: the
    /// `a=fmtp` parameters given are in every description, and room is
    /// made for them as the grandmaster changes.
    #[test]
    fn format_parameters_are_in_every_description_announced() {
        use crate::proto::fmtp::{ChannelOrder, TimestampMode};
        let mut parameters = FormatParameters::default();
        parameters.channel_order = Some(ChannelOrder::parse("ST").unwrap());
        parameters.timestamp_mode = Some(TimestampMode::New);
        parameters.timestamp_delay_us = Some(1000);
        let stream = ptp_stream(1, 9);
        let mut announcement =
            Announcement::described(stream.origin, stream, None, parameters.clone(), None);
        let line = "a=fmtp:97 channel-order=SMPTE2110.(ST); TSMODE=NEW; TSDELAY=1000\r\n";
        for n in 2..=20u8 {
            let sdp = std::str::from_utf8(&announcement.packet()[sap::HEADER_LEN..]).unwrap();
            assert!(sdp.contains(line), "{sdp}");
            let parsed = crate::proto::sdp::Sdp::parse(sdp).unwrap();
            assert_eq!(parsed.format_parameters(&parsed.streams()[0]), parameters);
            assert!(announcement.follow_grandmaster(ClockIdentity([n; 8]), &AtomicU64::new(0)));
        }
        announcement.stream.session_version = u64::MAX - 1;
        assert!(announcement.follow_grandmaster(ClockIdentity([0xff; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.overflows, 0);
    }

    /// Without the mark a description is what it was, byte for byte; with
    /// it, that and one line more, in every version, on one leg and two,
    /// and what is read of it is the same stream.
    #[test]
    fn the_mark_of_a_stream_passed_on_is_one_line_more_and_nothing_else() {
        let mark = PassedOn::from_network("theatre-1").unwrap();
        let line = "a=anyway-passed-on:theatre-1\r\n";
        let text =
            |a: &Announcement| String::from_utf8(a.packet()[sap::HEADER_LEN..].to_vec()).unwrap();
        let stream = ptp_stream(1, 9);
        let mut second = stream.clone();
        second.destination = Ipv4Addr::new(239, 1, 2, 99);
        second.source = Some(Ipv4Addr::new(203, 0, 113, 9));
        let mids = LEG_MIDS.iter().map(|mid| mid.to_string()).collect();
        let legs = Duplicates::new(mids, vec![stream.clone(), second]).unwrap();
        for legs in [None, Some(legs)] {
            let make = |mark| {
                Announcement::described(
                    stream.origin,
                    stream.clone(),
                    legs.clone(),
                    FormatParameters::default(),
                    mark,
                )
            };
            let (mut plain, mut marked) = (make(None), make(Some(mark.clone())));
            let written = match &legs {
                None => stream.to_sdp(),
                Some(legs) => legs.to_sdp(),
            };
            assert_eq!(text(&plain), written);
            for n in 2..=20u8 {
                assert_eq!(text(&marked), text(&plain) + line);
                let streams =
                    |a: &Announcement| crate::proto::sdp::Sdp::parse(&text(a)).unwrap().streams();
                assert_eq!(streams(&marked), streams(&plain));
                assert_eq!(
                    crate::passed_on::passed_on(&text(&marked)),
                    Some(mark.clone())
                );
                assert!(!crate::passed_on::is_passed_on(&text(&plain)));
                for one in [&mut plain, &mut marked] {
                    assert!(one.follow_grandmaster(ClockIdentity([n; 8]), &AtomicU64::new(0)));
                }
            }
            marked.stream.session_version = u64::MAX - 1;
            assert!(marked.follow_grandmaster(ClockIdentity([0xff; 8]), &AtomicU64::new(0)));
            assert_eq!(marked.overflows, 0);
        }
    }

    #[test]
    fn a_stream_that_names_no_grandmaster_is_left_alone() {
        let mut stream = ptp_stream(1, 3);
        stream.ref_clock = RefClock::Local;
        let mut announcement = Announcement::new(stream.origin, stream);
        assert!(!announcement.follow_grandmaster(ClockIdentity([2; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.stream.session_version, 3);
    }

    #[test]
    fn room_is_made_for_the_largest_description_a_stream_comes_to_have() {
        // From a 1-digit version to the longest, and through grandmasters
        // whose text is as long as any.
        let stream = ptp_stream(0, 9);
        let mut announcement = Announcement::new(stream.origin, stream);
        for n in 1..=200u8 {
            assert!(announcement.follow_grandmaster(ClockIdentity([n; 8]), &AtomicU64::new(0)));
        }
        announcement.stream.session_version = u64::MAX - 1;
        assert!(announcement.follow_grandmaster(ClockIdentity([0xff; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.overflows, 0);
        assert_eq!(announcement.stream.session_version, u64::MAX);
    }

    #[test]
    fn an_unfitting_grandmaster_is_counted_once_however_often_it_is_seen() {
        let stream = ptp_stream(1, 9);
        let exact = stream.to_sdp().len();
        let mut announcement = Announcement::with_capacity(stream.origin, stream, exact).unwrap();
        let record = AtomicU64::new(0);
        // One packet a millisecond: a second's worth of the same change.
        for _ in 0..1_000 {
            assert!(!announcement.follow_grandmaster(ClockIdentity([2; 8]), &record));
        }
        assert_eq!(announcement.overflows, 1);
        assert_eq!(
            record.load(Ordering::Relaxed),
            10,
            "one version taken, not 1,000"
        );
    }

    #[test]
    fn a_description_that_does_not_fit_leaves_the_old_announcement() {
        let stream = ptp_stream(1, 9);
        let exact = stream.to_sdp().len();
        let mut announcement =
            Announcement::with_capacity(stream.origin, stream.clone(), exact).unwrap();
        let before = announcement.packet().to_vec();
        // Version 10 has a digit more.
        assert!(!announcement.follow_grandmaster(ClockIdentity([2; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.overflows, 1);
        assert_eq!(announcement.packet(), before);
        assert_eq!(announcement.stream, stream, "the stream is as announced");
        // A description that does not fit even the first time is refused.
        assert!(Announcement::with_capacity(stream.origin, stream, exact - 1).is_none());
    }

    #[test]
    fn a_version_is_higher_than_any_announced_before_it() {
        let versions = Versions::default();
        let origin = Ipv4Addr::new(192, 0, 2, 140);
        let (first, cell) = versions.next(origin, 1, 1_800_000_000);
        assert_eq!(first, 1_800_000_000);
        // The same second, and a clock set back: one higher each time.
        assert_eq!(versions.next(origin, 1, 1_800_000_000).0, 1_800_000_001);
        assert_eq!(versions.next(origin, 1, 1_700_000_000).0, 1_800_000_002);
        // A grandmaster change in an open session raises the next open's.
        cell.fetch_max(1_800_000_010, Ordering::Relaxed);
        assert_eq!(versions.next(origin, 1, 1_800_000_000).0, 1_800_000_011);
        // Later, the time again.
        assert_eq!(versions.next(origin, 1, 1_800_001_000).0, 1_800_001_000);
        // Another session, or the same id from another address, is its own.
        assert_eq!(versions.next(origin, 2, 1_800_000_000).0, 1_800_000_000);
        assert_eq!(
            versions
                .next(Ipv4Addr::new(192, 0, 2, 141), 1, 1_800_000_000)
                .0,
            1_800_000_000
        );
    }

    #[test]
    fn a_grandmaster_change_is_above_every_version_another_open_session_announced() {
        // The replace flow: the old session is open when the new one opens.
        let origin = Ipv4Addr::new(192, 0, 2, 150);
        let (a_version, record) = next_version(origin, 9, 1_800_000_000);
        let (b_version, _) = next_version(origin, 9, 1_800_000_000);
        assert_eq!(b_version, a_version + 1);
        let mut a = Announcement::new(origin, ptp_stream(1, a_version));
        assert!(a.follow_grandmaster(ClockIdentity([2; 8]), &record));
        assert!(
            a.stream.session_version > b_version,
            "{} after {b_version}",
            a.stream.session_version
        );
    }

    /// What a receiver is told apart from the version: the description
    /// without its `o=` line.
    fn content(stream: &StreamInfo) -> String {
        stream
            .to_sdp()
            .lines()
            .filter(|line| !line.starts_with("o="))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn sessions_of_one_id_never_announce_two_descriptions_under_one_version() {
        // A model: up to four streams of one session open at once, opened
        // and closed at random, each following grandmasters at random,
        // with the time moving on now and then. 4,000 steps, three
        // grandmasters and two names (so contents repeat, and the same
        // content may carry the same version in two streams).
        let versions = Versions::default();
        let origin = Ipv4Addr::new(192, 0, 2, 160);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let mut slots: Vec<Option<(Announcement, Arc<AtomicU64>)>> = (0..4).map(|_| None).collect();
        let mut announced: HashMap<u64, String> = HashMap::new();
        let mut note = |stream: &StreamInfo| {
            let content = content(stream);
            let seen = announced
                .entry(stream.session_version)
                .or_insert(content.clone());
            assert_eq!(*seen, content, "version {}", stream.session_version);
        };
        let mut now = 1_800_000_000u64;
        let (mut opens, mut changes) = (0, 0);
        for _ in 0..4_000 {
            if random(40) == 0 {
                now += 1 + random(3);
            }
            let slot = random(4) as usize;
            match (&mut slots[slot], random(10)) {
                (None, _) => {
                    let (version, record) = versions.next(origin, 5, now);
                    let mut stream = ptp_stream(random(3) as u8, version);
                    stream.name = format!("name {}", random(2));
                    note(&stream);
                    slots[slot] = Some((Announcement::new(origin, stream), record));
                    opens += 1;
                }
                (Some(_), 0) => slots[slot] = None,
                (Some((announcement, record)), _) => {
                    let before = announcement.stream.session_version;
                    let grandmaster = ClockIdentity([random(3) as u8; 8]);
                    if announcement.follow_grandmaster(grandmaster, record) {
                        assert!(announcement.stream.session_version > before);
                        note(&announcement.stream);
                        changes += 1;
                    } else {
                        assert_eq!(announcement.stream.session_version, before);
                    }
                }
            }
        }
        assert!(
            opens > 300 && changes > 1_000,
            "{opens} opens, {changes} changes"
        );
    }

    #[test]
    fn versions_of_sessions_nothing_holds_are_forgotten_and_never_reused() {
        let versions = Versions::default();
        let origin = Ipv4Addr::new(192, 0, 2, 170);
        let (kept, held) = next_in(&versions, origin, 1, 1_800_000_000);
        let (_, dropped) = next_in(&versions, origin, 2, 1_800_000_000);
        drop(dropped);
        assert_eq!(versions.len(), 2);
        // The same second: what is below the time is not forgotten yet...
        let (_, _) = next_in(&versions, origin, 3, 1_800_000_000);
        assert_eq!(versions.len(), 3);
        // ...and a second later the unheld ones go, and the held one stays.
        let (again, _) = next_in(&versions, origin, 3, 1_800_000_001);
        assert_eq!(versions.len(), 2, "ids 1 (held) and 3");
        assert_eq!(again, 1_800_000_001);
        // A forgotten id is numbered from the time, above what it had.
        let (back, _) = next_in(&versions, origin, 2, 1_800_000_002);
        assert!(back > 1_800_000_000);
        // A held session's raised version is not forgotten.
        held.fetch_max(1_900_000_000, Ordering::Relaxed);
        assert_eq!(
            next_in(&versions, origin, 1, 1_800_000_003).0,
            1_900_000_001
        );
        assert!(kept < 1_900_000_000);
    }

    fn next_in(versions: &Versions, origin: Ipv4Addr, id: u64, now: u64) -> (u64, Arc<AtomicU64>) {
        versions.next(origin, id, now)
    }

    #[test]
    fn the_test_time_scale_cannot_make_a_session_flood() {
        let session = SendSession::open(
            Ipv4Addr::LOCALHOST,
            SendConfig {
                destination: Some(Ipv4Addr::new(239, 69, 250, 14)),
                ..SendConfig::new("scale test", 2)
            },
            None,
            ClockModel::fixed(0, 0),
        );
        let Ok(mut session) = session else { return };
        for (asked, held) in [
            (0, 1),
            (1, 1),
            (1_000, 1_000),
            (1_001, 1_000),
            (u32::MAX, 1_000),
        ] {
            session.set_time_scale_for_tests(asked);
            assert_eq!(session.time_scale, held);
        }
    }

    #[test]
    fn a_pruned_session_is_not_numbered_below_what_it_announced_when_the_clock_steps_back() {
        let versions = Versions::default();
        let origin = Ipv4Addr::new(192, 0, 2, 180);
        let (first, held) = versions.next(origin, 1, 1_000);
        assert_eq!(first, 1_000);
        drop(held);
        // Another session's open, a second later, forgets it...
        versions.next(origin, 2, 1_001);
        assert_eq!(versions.len(), 1);
        // ...and the clock is set back: still above the 1,000 announced.
        let (again, _) = versions.next(origin, 1, 990);
        assert!(again > 1_000, "{again}");
    }

    #[test]
    fn opens_and_grandmaster_changes_of_one_session_never_share_a_version() {
        // A thread raises the version of an open stream, as a grandmaster
        // change does, while opens of the same session are made: at least
        // 200,000 opens and more than 1,000 raises, and the two at the
        // same time. (On a machine slow to start a thread the 200,000
        // opens were once over before the first raise.)
        const OPENS: usize = 200_000;
        const RAISES: usize = 1_000;
        let versions = Arc::new(Versions::default());
        let origin = Ipv4Addr::new(192, 0, 2, 190);
        let (first, held) = versions.next(origin, 1, 1_000);
        let stop = Arc::new(AtomicBool::new(false));
        let raises = Arc::new(AtomicUsize::new(0));
        let raiser = {
            let (held, stop, raises) = (held.clone(), stop.clone(), raises.clone());
            std::thread::spawn(move || {
                let mut taken = vec![first];
                let mut own = first;
                // Its own limit, far above what is asked of it.
                while !stop.load(Ordering::Relaxed) && taken.len() < 400 * RAISES {
                    own = raise(&held, own);
                    taken.push(own);
                    raises.store(taken.len(), Ordering::Relaxed);
                }
                taken
            })
        };
        // Not before the raiser has begun.
        while raises.load(Ordering::Relaxed) == 0 {
            std::thread::yield_now();
        }
        let mut taken: Vec<u64> = Vec::with_capacity(OPENS);
        // Until both have done enough; and no further than 50 times the
        // opens, should the raiser never get to run.
        while (taken.len() < OPENS || raises.load(Ordering::Relaxed) <= RAISES + 1)
            && taken.len() < 50 * OPENS
        {
            taken.push(versions.next(origin, 1, 1_000).0);
        }
        assert!(taken.len() >= OPENS, "{} opens", taken.len());
        stop.store(true, Ordering::Relaxed);
        let raised = raiser.join().unwrap();
        assert!(raised.len() > RAISES, "{} raises", raised.len());
        taken.extend(raised);
        let total = taken.len();
        taken.sort_unstable();
        taken.dedup();
        assert_eq!(taken.len(), total, "{} shared", total - taken.len());
    }

    #[test]
    fn the_packet_buffer_is_made_whole_at_open() {
        let session = SendSession::open(
            Ipv4Addr::LOCALHOST,
            SendConfig {
                destination: Some(Ipv4Addr::new(239, 69, 250, 13)),
                ..SendConfig::new("buffer test", 8)
            },
            None,
            ClockModel::fixed(0, 0),
        );
        // Without multicast on the loopback interface, nothing to look at.
        let Ok(session) = session else { return };
        // 12 bytes of RTP header, 48 frames of 8 channels of 3 bytes.
        assert_eq!(session.packet.capacity(), 12 + 48 * 8 * 3);
        assert_eq!(session.samples.len(), 48 * 8);
    }

    // The counting allocator of this crate's tests: the work of a call that
    // finds a new grandmaster must not allocate either.
    pub(crate) mod counting {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            pub static COUNTING: Cell<bool> = const { Cell::new(false) };
            pub static EVENTS: Cell<usize> = const { Cell::new(0) };
        }

        pub struct Counting;

        fn count() {
            if COUNTING.try_with(Cell::get).unwrap_or(false) {
                let _ = EVENTS.try_with(|c| c.set(c.get() + 1));
            }
        }

        // SAFETY: every call is passed on to the system allocator unchanged.
        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                count();
                unsafe { System.alloc(layout) }
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                count();
                unsafe { System.dealloc(ptr, layout) }
            }
            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                count();
                unsafe { System.realloc(ptr, layout, new_size) }
            }
        }
    }

    #[global_allocator]
    static ALLOCATOR: counting::Counting = counting::Counting;

    #[test]
    fn finding_a_new_grandmaster_allocates_nothing() {
        use counting::{COUNTING, EVENTS};
        let stream = ptp_stream(0, 1);
        let mut announcement = Announcement::new(stream.origin, stream);
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        for n in 1..=100u8 {
            assert!(announcement.follow_grandmaster(ClockIdentity([n; 8]), &AtomicU64::new(0)));
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0);
        assert_eq!(announcement.stream.session_version, 101);
    }

    fn two_leg_stream(grandmaster: u8, version: u64) -> (StreamInfo, Duplicates) {
        let first = ptp_stream(grandmaster, version);
        let mut second = first.clone();
        second.destination = Ipv4Addr::new(239, 69, 250, 112);
        second.source = Some(Ipv4Addr::new(198, 51, 100, 130));
        let mids = LEG_MIDS.iter().map(|mid| mid.to_string()).collect();
        let legs = Duplicates::new(mids, vec![first.clone(), second]).unwrap();
        (first, legs)
    }

    #[test]
    fn a_duplicated_announcement_is_the_dup_description_and_follows_the_grandmaster_on_both_legs() {
        use counting::{COUNTING, EVENTS};
        let (stream, legs) = two_leg_stream(1, 41);
        let origin = stream.origin;
        let mut announcement = Announcement::duplicated(origin, stream, legs.clone());
        let sdp = legs.to_sdp();
        assert_eq!(
            announcement.packet(),
            sap::write(false, sap::id_hash(&sdp), origin, &sdp)
        );
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        for n in 2..=101u8 {
            assert!(announcement.follow_grandmaster(ClockIdentity([n; 8]), &AtomicU64::new(0)));
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0, "no allocation");
        let now = announcement.legs.as_ref().unwrap();
        for leg in now.streams() {
            assert_eq!(leg.session_version, 141);
            assert_eq!(
                leg.ref_clock,
                RefClock::Ptp {
                    grandmaster: ClockIdentity([101; 8]),
                    domain: 0
                }
            );
        }
        assert_eq!(&now.streams()[0], &announcement.stream);
        let sdp = now.to_sdp();
        assert_eq!(announcement.packet()[sap::HEADER_LEN..], *sdp.as_bytes());
        assert_eq!(sdp.matches("65-65-65-65-65-65-65-65").count(), 2, "{sdp}");
        // Room for the largest it can come to be.
        announcement.stream.session_version = u64::MAX - 1;
        assert!(announcement.follow_grandmaster(ClockIdentity([0xff; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.overflows, 0);
    }

    #[test]
    fn a_duplicated_description_that_does_not_fit_leaves_both_legs_as_announced() {
        let (stream, legs) = two_leg_stream(1, 9);
        let exact = legs.to_sdp().len();
        let mut announcement = Announcement::make(
            stream.origin,
            stream,
            Some(legs.clone()),
            FormatParameters::default(),
            None,
            OwnedWords::default(),
            exact,
        )
        .unwrap();
        let before = announcement.packet().to_vec();
        assert!(!announcement.follow_grandmaster(ClockIdentity([2; 8]), &AtomicU64::new(0)));
        assert_eq!(announcement.overflows, 1);
        assert_eq!(announcement.packet(), before);
        assert_eq!(announcement.legs.as_ref(), Some(&legs));
    }

    /// Measures, on loopback, what the second leg's send costs the first:
    /// the time of each leg's `sendto` (non-blocking, as a two-leg session
    /// has them) when one follows the other, and the lateness of the
    /// packets of a one-leg and a two-leg session. Prints only; run by
    /// hand:
    ///
    /// `cargo test -p anyway-stream --lib --release measure_two_leg_send_timing -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, printed: run by hand"]
    fn measure_two_leg_send_timing() {
        let second = if cfg!(target_os = "linux") {
            Ipv4Addr::new(127, 0, 0, 2)
        } else {
            Ipv4Addr::LOCALHOST
        };
        let (group_a, group_b) = (
            Ipv4Addr::new(239, 69, 253, 30),
            Ipv4Addr::new(239, 69, 253, 31),
        );
        let _members = (
            member_on(Ipv4Addr::LOCALHOST, group_a),
            member_on(second, group_b),
        );
        let open = |two: bool| {
            let mut config = SendConfig::new("two leg timing", 2);
            config.destination = Some(group_a);
            if two {
                let mut leg = SecondaryLeg::new(second);
                leg.destination = Some(group_b);
                config.secondary = Some(leg);
            }
            let model = ClockModel::fixed(local_now_ns(), 1_797_000_000_000_000_000);
            SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap()
        };
        let stats = |mut ns: Vec<i64>| {
            ns.sort_unstable();
            let at = |q: f64| ns[((ns.len() - 1) as f64 * q) as usize] as f64 / 1e3;
            format!(
                "median {:.1} µs, 99% {:.1} µs, 99.9% {:.1} µs, worst {:.1} µs",
                at(0.5),
                at(0.99),
                at(0.999),
                at(1.0)
            )
        };
        // Each leg's sendto, one after the other, as `send_on_every_leg`
        // makes them, at one packet a millisecond.
        let mut session = open(true);
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        while session.send_next(&mut tone).resynced {}
        let (mut first, mut then) = (Vec::new(), Vec::new());
        for _ in 0..10_000 {
            let t0 = local_now_ns();
            session.legs[0].send(&session.packet, false, false).unwrap();
            let t1 = local_now_ns();
            session.legs[1].send(&session.packet, false, false).unwrap();
            let t2 = local_now_ns();
            first.push(t1 - t0);
            then.push(t2 - t1);
            net::sleep_until(t2 + 1_000_000);
        }
        eprintln!("first leg's sendto: {}", stats(first));
        eprintln!("second leg's sendto, after it: {}", stats(then));
        // The lateness of the packets (the first leg's send follows it at
        // once) of a one-leg and a two-leg session, 5,000 packets each.
        for two in [false, true] {
            let mut session = open(two);
            let mut late = Vec::new();
            while late.len() < 5_000 {
                let sent = session.send_next(&mut tone);
                if !sent.resynced {
                    assert!(!sent.failed);
                    late.push(sent.late_ns);
                }
            }
            eprintln!("lateness, {} leg(s): {}", session.leg_count(), stats(late));
        }
    }

    #[test]
    fn streams_from_one_machine_get_different_addresses() {
        let here = Ipv4Addr::new(192, 0, 2, 130);
        let a = default_group(here, "Anyway test");
        let b = default_group(here, "Example input loop");
        assert_ne!(a, b);
        assert_eq!(a.octets()[..2], [239, 69]);
        // The same every run, so a subscription survives a restart.
        assert_eq!(a, default_group(here, "Anyway test"));
        // And different on another machine sending the same name.
        assert_ne!(
            a,
            default_group(Ipv4Addr::new(192, 0, 2, 131), "Anyway test")
        );
    }

    /// Two names whose default groups are one, as 16 bits of a hash meet now and then: each keeps
    /// its address, whatever is open and in whichever order, and the second is told of the first,
    /// unless a receiver tells them apart by the port or they leave from different addresses.
    #[test]
    fn a_second_stream_on_one_group_and_port_is_said_and_no_address_changes() {
        let (here, there) = (Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 0, 2));
        let first = "Groups that meet";
        let group = default_group(here, first);
        let meets = |from| {
            (0..)
                .map(|n| format!("Groups that meet {n}"))
                .find(|name| default_group(from, name) == group)
                .unwrap()
        };
        let (second, elsewhere) = (meets(here), meets(there));
        let open = |from, name: &str, port, to: Option<Ipv4Addr>| {
            let mut config = SendConfig::new(name, 2);
            (config.port, config.destination) = (port, to);
            let session = SendSession::open(from, config, None, ClockModel::fixed(0, 0)).unwrap();
            assert_eq!(session.stream().destination, group, "{name}");
            let said = session.warnings().join("\n");
            assert_eq!(said.contains("is sent there too"), !said.is_empty());
            (session, said)
        };
        for (one, two) in [(first, second.as_str()), (&second, first)] {
            let a = open(here, one, 5004, None);
            assert_eq!(a.1, "");
            let b = open(here, two, 5004, None);
            assert!(b.1.contains(&format!("\"{one}\"")), "{}", b.1);
            assert!(open(here, "Asked", 5004, Some(group)).1.contains(one));
            // The same stream opened again before it is closed.
            drop(b);
            assert_eq!(open(here, one, 5004, None).1, "");
            assert_eq!(open(here, two, 5006, None).1, "");
        }
        let _a = open(here, first, 5004, None);
        // Opened again under a new name; and another stream of the same name.
        for (name, id, said) in [
            ("Renamed", session_id(here, first), false),
            (first, 77, true),
        ] {
            let mut config = SendConfig::new(name, 2);
            (config.destination, config.session_id) = (Some(group), Some(id));
            let again = SendSession::open(here, config, None, ClockModel::fixed(0, 0)).unwrap();
            assert_eq!(!again.warnings().is_empty(), said, "{name}");
        }
        if cfg!(target_os = "linux") {
            assert_eq!(open(there, &elsewhere, 5004, None).1, "");
        }
    }

    #[test]
    fn a_stream_keeps_its_session_identity_from_run_to_run() {
        // Found with Dante Controller: each run of one stream was listed as
        // another stream, because its session id was the time it started.
        let here = Ipv4Addr::new(192, 0, 2, 130);
        let id = session_id(here, "Anyway test");
        assert_eq!(id, session_id(here, "Anyway test"));
        assert_ne!(id, session_id(here, "Anyway loop"));
        assert_ne!(id, session_id(Ipv4Addr::new(192, 0, 2, 131), "Anyway test"));
        // A number any SDP reader takes: not zero, and within 32 bits.
        assert!(id != 0 && id <= u32::MAX as u64);
    }

    #[test]
    fn a_config_starts_from_what_existing_callers_got() {
        let config = SendConfig::new("Anyway test", 2);
        assert_eq!(config.name, "Anyway test");
        assert_eq!(config.channels, 2);
        // The group and the session id settled by the address and name,
        // the AES67 port, PTP domain 0.
        assert_eq!(config.destination, None);
        assert_eq!(config.port, 5004);
        assert_eq!(config.domain, 0);
        assert_eq!(config.session_id, None);
    }

    #[test]
    fn an_unlocked_clock_or_another_domain_is_refused() {
        assert!(check_clock(true, 0, 0).is_ok());
        assert!(check_clock(true, 127, 127).is_ok());
        assert!(matches!(check_clock(false, 0, 0), Err(SendError::NoLock)));
        assert!(matches!(
            check_clock(true, 1, 0),
            Err(SendError::Domain {
                asked: 1,
                service: 0
            })
        ));
        // Another domain is refused even before a lock: waiting for one
        // would not help.
        assert!(matches!(
            check_clock(false, 2, 0),
            Err(SendError::Domain {
                asked: 2,
                service: 0
            })
        ));
        assert_eq!(
            SendError::NoLock.to_string(),
            "the clock is not locked to a PTP leader"
        );
        assert_eq!(
            SendError::Domain {
                asked: 1,
                service: 0
            }
            .to_string(),
            "the stream asks for PTP domain 1, and the clock service follows domain 0"
        );

        // And opening a stream asks the same of the service given.
        let open = |domain: u8, service: u8| {
            SendSession::open(
                Ipv4Addr::new(192, 0, 2, 130),
                SendConfig {
                    destination: Some(Ipv4Addr::new(239, 69, 250, 12)),
                    domain,
                    ..SendConfig::new("clock test", 2)
                },
                Some(Arc::new(PtpService::unstarted(service))),
                ClockModel::fixed(0, 0),
            )
        };
        assert!(matches!(open(0, 0), Err(SendError::NoLock)));
        assert!(matches!(
            open(3, 0),
            Err(SendError::Domain {
                asked: 3,
                service: 0
            })
        ));
    }

    /// The test hook drops the packets it is asked to, as a network would:
    /// each is counted as sent and never reaches a listener, and the ones
    /// around it do. On loopback only.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_packet_dropped_for_a_test_is_counted_as_sent_and_never_arrives() {
        let group = Ipv4Addr::new(239, 69, 250, 91);
        let interface = Ipv4Addr::LOCALHOST;
        let listener = match net::open_receiver(group, 5004, interface, true) {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("no multicast on loopback here ({error}): skipped");
                return;
            }
        };
        let mut config = SendConfig::new("drop hook test", 2);
        config.destination = Some(group);
        let mut session = SendSession::open(
            interface,
            config,
            None,
            ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
        )
        .expect("a free-running session opens on loopback");
        let mut tone = Tone::new(1000.0, -20.0, SAMPLE_RATE, 2);
        for n in 0..20 {
            if n == 9 || n == 10 {
                session.drop_next_packet_for_tests();
            }
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced, "packet {n}: {sent:?}");
        }
        assert_eq!(session.sent(), 20, "dropped packets count as sent");
        let mut buf = [0u8; 2048];
        let mut heard = Vec::new();
        while let Ok(length) = listener.recv(&mut buf) {
            let packet = crate::proto::rtp::RtpPacket::parse(&buf[..length]).unwrap();
            heard.push(packet.header.sequence);
            if heard.len() == 20 {
                break;
            }
        }
        if heard.is_empty() {
            eprintln!("nothing heard on loopback multicast here: skipped");
            return;
        }
        assert_eq!(heard.len(), 18, "{heard:?}");
        let first = heard[0];
        let expected: Vec<u16> = (0u16..20)
            .filter(|n| *n != 9 && *n != 10)
            .map(|n| first.wrapping_add(n))
            .collect();
        assert_eq!(
            heard, expected,
            "the ones around the dropped packets arrive"
        );
    }
}
