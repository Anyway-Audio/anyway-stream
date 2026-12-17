// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Receives one stream: joins it, chooses what it is timed by, and keeps
//! its audio and its clock ready for whoever plays or records it.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::anchor::{
    Action, AnchorWriter, MediaAnchor, Reanchoring, ReceiveEvent, RestartKind, Retime, SourceKind,
};
use crate::clock::{ClockModel, ClockSource, MediaClock};
use crate::link::{LinkChange, Membership};
use crate::media_clock::MediaClockKind;
use crate::net;
use crate::proto::sdp::{RefClock, StreamInfo};
use crate::ptp_service::PtpService;
use crate::receiver::{CountsReader, ReceiveCounts, Receiver, ReceiverConfig, ReceiverStats};
use crate::redescribe::{DescriptionSource, DescriptionWatch, Trust, Unreadable};
use crate::ring::RingReader;
use crate::sleep;
use crate::stream_clock::{SharedStreamClock, StreamClock};

/// What a link offset leaves for the audio's trip across the network, on
/// top of whatever the sound card itself needs.
pub const NETWORK_ALLOWANCE_MS: f64 = 10.0;
/// The same when the stream is timed from its own packets, which is what
/// a receiver on Wi-Fi does: packets there come in bursts.
pub const STREAM_ALLOWANCE_MS: f64 = 60.0;
/// How far behind such a stream a recording reads it.
pub const STREAM_RECORD_BEHIND_MS: f64 = 250.0;

/// Where the loop that records a stream and reads its level has got to.
#[derive(Default)]
pub struct ReadCursor {
    /// Where the stream stood when its first packet came: nothing before
    /// that can be read, and its absence is not a gap.
    began: Option<u32>,
    /// The next frame to read.
    cursor: Option<u32>,
}

impl ReadCursor {
    /// The frames to read now, as (first, count). `head` is one past the
    /// newest frame received and `target` where reading should have
    /// reached by now.
    pub fn advance(
        &mut self,
        head: Option<u32>,
        target: Option<u32>,
        rate: u32,
    ) -> Option<(u32, usize)> {
        self.began = self.began.or(head);
        let (Some(began), Some(target)) = (self.began, target) else {
            self.cursor = None;
            return None;
        };
        // More than a second out is no wait and no backlog: the clock or
        // the stream has jumped, and reading begins again from here.
        let begin_again = |reading: &mut ReadCursor| {
            reading.began = Some(target);
            reading.cursor = Some(target);
            None
        };
        match self.cursor {
            Some(from) => match target.wrapping_sub(from) as i32 {
                frames if frames < 0 || frames > rate as i32 => begin_again(self),
                0 => None,
                frames => {
                    self.cursor = Some(target);
                    Some((from, frames as usize))
                }
            },
            None => match target.wrapping_sub(began) as i32 {
                ahead if ahead < -(rate as i32) => begin_again(self),
                ahead if ahead < 0 => None,
                _ => {
                    self.cursor = Some(target);
                    None
                }
            },
        }
    }
}

/// Why a stream is timed from its own packets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    /// It was asked for, whatever clock the stream names.
    Asked,
    /// The stream names no PTP clock; or, when a PTP service was given, it
    /// names PTP in another domain than the service's
    /// ([`PtpService::domain`]). With no service, a stream naming PTP in
    /// any domain is [`Why::NoLock`] instead.
    NoPtpNamed,
    /// The PTP service had no lock when the stream was started.
    NoLock,
    /// The lock had more jitter than a wire gives.
    NoisyLock {
        /// The lock's jitter, in nanoseconds.
        jitter_ns: f64,
    },
    /// The description says the stream's media clock is the sender's own
    /// (`mediaclk:sender`): no offset turns PTP time into its timestamps,
    /// whatever reference clock it names.
    SenderMediaClock,
    /// The description gives a `mediaclk` form this receiver does not know
    /// (see [`MediaClockKind::Other`]): no offset can be trusted to turn
    /// PTP time into its timestamps.
    OtherMediaClock,
}

impl Why {
    /// Why a stream whose description says `kind` is timed from its own
    /// packets: [`Why::SenderMediaClock`] for `sender`,
    /// [`Why::OtherMediaClock`] for anything else.
    pub fn from_media_clock(kind: &MediaClockKind) -> Why {
        match kind {
            MediaClockKind::Sender => Why::SenderMediaClock,
            _ => Why::OtherMediaClock,
        }
    }
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::Asked => f.write_str("asked for"),
            Why::NoPtpNamed => f.write_str("the stream names no PTP clock"),
            Why::NoLock => f.write_str("no PTP lock"),
            Why::NoisyLock { jitter_ns } => write!(
                f,
                "the PTP lock is too noisy (jitter {:.1} ms)",
                jitter_ns / 1e6
            ),
            Why::SenderMediaClock => f.write_str(
                "its description says its media clock is the sender's own (mediaclk:sender), \
                 not derived from PTP",
            ),
            Why::OtherMediaClock => f.write_str(
                "its description gives a media clock (mediaclk) this receiver does not know, \
                 so none it can derive from PTP",
            ),
        }
    }
}

/// [`ReceiveSession::timing_now`]'s word: not retimed since the start,
/// or retimed to PTP, or to arrival for one of the two media clock
/// reasons a description read again can give.
const RETIMED_NOT: u8 = 0;
const RETIMED_PTP: u8 = 1;
const RETIMED_SENDER: u8 = 2;
const RETIMED_OTHER: u8 = 3;

/// What a received stream is timed by.
#[derive(Clone, Debug, PartialEq)]
pub enum Timing {
    /// The PTP clock the stream names.
    Ptp,
    /// The stream's own packets (see [`crate::stream_clock`]).
    Stream {
        /// Why it is not timed by PTP.
        why: Why,
    },
}

/// How a receiving session is doing.
#[derive(Clone, Debug, PartialEq)]
pub enum Health {
    /// Receiving, or waiting for packets.
    Running,
    /// The last read from the network failed, other than by timing out.
    Failing {
        /// The error, as a sentence.
        error: String,
    },
    /// The receiving thread has ended, for whatever reason.
    Stopped,
}

/// A lock whose holder panicked is taken as it stands: the counters it
/// guards are still readable.
fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The most channels a stream may have to be received. AES67 streams carry
/// 1 to 8; 64 covers a MADI-sized stream and 256 the widest the Mac sound
/// card receives. A description naming more is
/// refused by [`ReceiveSession::start`] before anything is set aside for it,
/// since the ring and each feed that plays it are sized by the channel count.
pub const MAX_CHANNELS: u16 = 256;

/// [`ReceiveSession::realtime`] before the thread has asked.
const REALTIME_UNKNOWN: u32 = 2;
/// The buffer a stream's datagrams are read into: one byte more than the
/// longest taken, the 8,952 bytes of UDP payload ST 2110-10's extended
/// size allows (8,960 octets with the UDP header, clause 6.4). AES67's
/// packets carry at most 1,440 bytes of audio (clause 6.3); a datagram
/// that fills the buffer was cut by the read, and is refused.
const RECEIVE_BUFFER_BYTES: usize = 8_953;

/// Yields the receiving thread gives a sleep being recorded by another
/// thread before it reads on without timing the packet: 64, about 64 µs
/// on an idle machine (not measured), where a record takes a few atomic
/// operations.
const RECORDING_WAITS: u32 = 64;

/// Nothing received yet, in [`ReceiveSession::last_packet_ns`]'s store.
const NO_PACKET: i64 = i64::MIN;

/// Decides, once, before anything is played. A lock with more jitter than
/// a wire gives (16 to 100 µs measured) is a lock over Wi-Fi or worse, and
/// would move the audio about more than it steadies it.
pub fn choose_timing(forced: bool, names_ptp: bool, locked: bool, jitter_ns: f64) -> Timing {
    let why = if forced {
        Why::Asked
    } else if !names_ptp {
        Why::NoPtpNamed
    } else if !locked {
        Why::NoLock
    } else if jitter_ns > 1_000_000.0 {
        Why::NoisyLock { jitter_ns }
    } else {
        return Timing::Ptp;
    };
    Timing::Stream { why }
}

/// Whether a session would time a stream by `clock` now, as
/// [`choose_timing`] judges at the start: it has a time and, when it is a
/// [`PtpService`]'s, its jitter is no more than a wire gives. A host's own
/// clock (`status` none) is the host's to judge, as at the start.
fn ptp_trusted(clock: Option<&dyn ClockSource>, status: Option<&PtpService>) -> bool {
    let Some(clock) = clock else {
        return false;
    };
    let locked = clock.clock().is_some();
    let jitter_ns = status.map_or(0.0, |ptp| ptp.status().follower.jitter_ns);
    choose_timing(false, true, locked, jitter_ns) == Timing::Ptp
}

/// What a stream is timed by, for [`ReceiveSession::start_with`].
#[non_exhaustive]
#[derive(Clone)]
pub enum ReceiveClock {
    /// A PTP service in the stream's PTP domain, if the caller has one: as
    /// [`ReceiveSession::start`] takes it.
    Ptp(Option<Arc<PtpService>>),
    /// A clock the host follows PTP by other means: as
    /// [`ReceiveSession::start_timed_by`] takes it.
    Host(Arc<dyn ClockSource>),
}

/// What a stream's description says beyond its [`StreamInfo`], for
/// [`ReceiveSession::start_with`]. Built from the stream
/// ([`StreamDescription::of`]) or from the description it was read from
/// ([`StreamDescription::from_sdp`]), then changed with the methods that
/// take and give it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamDescription {
    /// Where it can be read again.
    pub source: DescriptionSource,
    /// What it says the media clock is.
    pub media_clock: MediaClockKind,
    /// The sources its include-mode source filter allows (none: any): the
    /// group is joined for them and other sources' packets left out.
    pub sources: Vec<Ipv4Addr>,
    /// How many addresses its source filters named, when more than
    /// [`MAX_SOURCES`] (they were not gathered): refused at start.
    too_many_sources: Option<usize>,
}

impl StreamDescription {
    /// What `stream` alone says: given once ([`DescriptionSource::Fixed`]),
    /// its media clock from its offset ([`MediaClockKind::from_stream`]),
    /// and any source.
    pub fn of(stream: &StreamInfo) -> StreamDescription {
        StreamDescription {
            source: DescriptionSource::Fixed,
            media_clock: MediaClockKind::from_stream(stream),
            sources: Vec::new(),
            too_many_sources: None,
        }
    }

    /// What the description `sdp` says of `stream`, read from it: its media
    /// clock ([`MediaClockKind::of`]) and the sources its include filter
    /// allows ([`paradiso_proto::sdp::Sdp::include_sources`]); given once.
    /// Source filters naming more than [`MAX_SOURCES`] addresses are not
    /// read (that costs the square of their number), and
    /// [`ReceiveSession::start_with`] refuses the description.
    pub fn from_sdp(sdp: &paradiso_proto::sdp::Sdp, stream: &StreamInfo) -> StreamDescription {
        let named = source_filter_addresses(sdp);
        let too_many_sources = (named > MAX_SOURCES).then_some(named);
        StreamDescription {
            source: DescriptionSource::Fixed,
            media_clock: MediaClockKind::of(sdp, stream),
            sources: if too_many_sources.is_some() {
                Vec::new()
            } else {
                sdp.include_sources(stream.destination).unwrap_or_default()
            },
            too_many_sources,
        }
    }

    /// The same, readable again from `source`.
    pub fn read_again_from(mut self, source: DescriptionSource) -> StreamDescription {
        self.source = source;
        self
    }

    /// The same, with this media clock.
    pub fn media_clock(mut self, media_clock: MediaClockKind) -> StreamDescription {
        self.media_clock = media_clock;
        self
    }

    /// The same, taking packets from these sources only (none: any).
    pub fn sources(mut self, sources: Vec<Ipv4Addr>) -> StreamDescription {
        self.sources = sources;
        self.too_many_sources = None;
        self
    }
}

/// What a session receives, for [`ReceiveSession::start_with`]: the
/// stream, and the interface it comes in on. One stream on one interface
/// for now ([`ReceiveTarget::one`]); a stream sent twice over two networks
/// would be a second leg here, not another constructor.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiveTarget {
    /// The interface the stream comes in on.
    pub interface: Ipv4Addr,
    /// The stream.
    pub stream: StreamInfo,
}

impl ReceiveTarget {
    /// `stream`, received on `interface`.
    pub fn one(interface: Ipv4Addr, stream: &StreamInfo) -> ReceiveTarget {
        ReceiveTarget {
            interface,
            stream: stream.clone(),
        }
    }
}

/// How a stream is to be received.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReceiveOptions {
    /// Time the stream from its own packets whatever clock it names.
    pub stream_clock: bool,
    /// Follow changes in the network's delay ten times more slowly, when
    /// the stream is timed from its own packets.
    pub hold_delay: bool,
    /// How far behind the clock a recording reads the stream, in frames.
    /// By default 10 ms, or 250 ms when timed from the stream's packets.
    pub read_behind_frames: Option<u32>,
}

/// The clock a stream is timed by, and the PTP service it comes from, if
/// it does (which says when its time steps).
type TimedBy = (Arc<dyn ClockSource>, Option<Arc<PtpService>>);

/// The clock a session gives for playing its stream: the PTP clock, or
/// the stream's own recovered from its packets, whichever the stream is
/// timed by now (a description read again can change that: see
/// [`ReceiveEvent::RetimedFromPackets`]). It only passes on what the clock
/// in use says.
struct SessionClock {
    ptp: Option<Arc<dyn ClockSource>>,
    recovered: Arc<SharedStreamClock>,
    arrival: AtomicBool,
}

impl SessionClock {
    fn in_use(&self) -> &dyn ClockSource {
        match &self.ptp {
            Some(ptp) if !self.arrival.load(Ordering::Acquire) => ptp.as_ref(),
            _ => self.recovered.as_ref(),
        }
    }
}

impl ClockSource for SessionClock {
    fn clock(&self) -> Option<ClockModel> {
        self.in_use().clock()
    }

    fn try_clock(&self) -> Option<Option<ClockModel>> {
        self.in_use().try_clock()
    }
}

/// The most events a session keeps for [`ReceiveSession::events`].
const EVENTS_KEPT: usize = 256;

/// What a session noticed, for [`ReceiveSession::events`].
#[derive(Default)]
struct EventLog {
    /// The number of the oldest event held.
    first: u64,
    events: VecDeque<ReceiveEvent>,
}

impl EventLog {
    fn push(&mut self, event: ReceiveEvent) {
        self.events.push_back(event);
        if self.events.len() > EVENTS_KEPT {
            self.events.pop_front();
            self.first += 1;
        }
    }
}

/// The restarts `after` counts that `before` did not, by kind.
fn restarts_between(before: &ReceiveCounts, after: &ReceiveCounts) -> Vec<RestartKind> {
    let mut kinds = Vec::new();
    for (kind, was, now) in [
        (
            RestartKind::NewSsrc,
            before.ssrc_changes,
            after.ssrc_changes,
        ),
        (
            RestartKind::NewSequence,
            before.sequence_restarts,
            after.sequence_restarts,
        ),
        (
            RestartKind::TimestampJump,
            before.timestamp_jumps,
            after.timestamp_jumps,
        ),
        (RestartKind::Reset, before.resets, after.resets),
    ] {
        for _ in was..now {
            kinds.push(kind);
        }
    }
    kinds
}

/// The most sources a session takes packets from. A description that
/// names more is refused: at start ([`ReceiveSession::start_with`]), and
/// when read again (counted in [`ReceiveSession::refused_source_lists`]).
/// The group is joined for at most 8 of them in any case (more, and it is
/// joined for any source); this bounds the list each packet's source is
/// looked up in.
pub const MAX_SOURCES: usize = 64;

/// How many addresses the `source-filter` lines of `sdp` name, at session
/// and media level, counted with any repeats: at least as many as
/// [`paradiso_proto::sdp::Sdp::include_sources`] would gather, counted in
/// one pass, so that a list too long is refused before it is gathered.
pub(crate) fn source_filter_addresses(sdp: &paradiso_proto::sdp::Sdp) -> usize {
    sdp.attributes
        .iter()
        .chain(sdp.media.iter().flat_map(|m| m.attributes.iter()))
        .filter(|a| a.name == "source-filter")
        .map(|a| {
            // Past the mode, network type, address type and destination.
            a.value
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .count()
                .saturating_sub(4)
        })
        .sum()
}

/// `sources` as a session keeps them: sorted, each once, so that a
/// packet's source is found by a binary search; `None` for more than
/// [`MAX_SOURCES`].
fn source_list(mut sources: Vec<Ipv4Addr>) -> Option<Vec<Ipv4Addr>> {
    if sources.len() > MAX_SOURCES {
        return None;
    }
    sources.sort_unstable();
    sources.dedup();
    Some(sources)
}

/// Acts on the sources a description read again names: leaves the old
/// ones and joins for the new, and says so. Only when the announcement
/// passes the test every announcement of the stream does
/// ([`Reanchoring::vouched`]): it was sent from the address the stream's
/// packets arrive from, so nothing is followed before the first packet,
/// and a list of sources never vouches for itself. A description fetched
/// from the device itself (`from` none) is taken as it is, as
/// [`Reanchoring::described`] takes it. A list that is the same sources
/// in another order changes nothing. Says whether it followed.
#[allow(clippy::too_many_arguments)]
fn follow_sources(
    reanchoring: Option<&Reanchoring>,
    membership: &mut Membership,
    socket: &std::net::UdpSocket,
    allowed: &mut Vec<Ipv4Addr>,
    warning: &Mutex<Option<String>>,
    events: &Mutex<EventLog>,
    refused: &AtomicU64,
    from: Option<IpAddr>,
    sources: Vec<Ipv4Addr>,
) -> bool {
    if let Some(from) = from {
        if !reanchoring.is_some_and(|r| r.vouched(from).is_ok()) {
            return false;
        }
    }
    let Some(sources) = source_list(sources) else {
        refused.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    if sources == *allowed {
        return false;
    }
    let result = membership.change_sources(socket, &sources);
    *allowed = sources.clone();
    *recover(warning) = match &result {
        Ok(how) => how.warning.clone(),
        Err(error) => Some(format!("could not join for the new sources: {error}")),
    };
    recover(events).push(ReceiveEvent::SourcesFollowed { sources });
    true
}

/// Which sources a session takes packets from, and whether it joins the
/// group for them.
#[derive(Debug, Clone, Default)]
struct SourceCheck {
    /// The addresses packets are taken from; none: from any.
    allowed: Vec<Ipv4Addr>,
    /// Whether the group is joined for these sources.
    join: bool,
}

/// One path a stream comes in on (a "leg", as SMPTE ST 2022-7 calls it):
/// the interface, the address and port the stream is sent to there, and
/// the sources taken from it. A session receives on one leg for now.
#[derive(Debug, Clone)]
pub(crate) struct Leg {
    interface: Ipv4Addr,
    destination: Ipv4Addr,
    port: u16,
    check: SourceCheck,
}

impl Leg {
    /// `stream`, received on `interface` from the sources `check` allows.
    fn of(interface: Ipv4Addr, stream: &StreamInfo, check: SourceCheck) -> Leg {
        Leg {
            interface,
            destination: stream.destination,
            port: stream.port,
            check,
        }
    }
}

/// A leg as the receiving thread holds it: its socket, its membership of
/// the group, the sources it takes packets from, and what it last said of
/// its own failures and of its interface going away.
struct LegSocket {
    socket: std::net::UdpSocket,
    /// The stream's group, joined again when the interface comes back
    /// after going away (see `crate::link`).
    membership: Membership,
    /// The addresses packets are taken from; none: from any.
    allowed: Vec<Ipv4Addr>,
    /// Whether the group is joined for those sources.
    ssm: bool,
    /// When the interface went away, while it is away.
    away_since: Option<i64>,
    /// Whether the failure is set for a read, so that its lock is taken
    /// only when that changes, not for every packet.
    failing: bool,
    /// Whether a join again failed, told as the session's failure while
    /// it does.
    join_failing: bool,
}

impl LegSocket {
    /// Opens `leg`'s socket and joins its group; with what to say of the
    /// sources joined for, if anything.
    fn open(leg: &Leg) -> io::Result<(LegSocket, Option<String>)> {
        let SourceCheck { allowed, join: ssm } = leg.check.clone();
        let joined_for: &[Ipv4Addr] = if ssm { &allowed } else { &[] };
        let (socket, how) =
            net::open_receiver_from(leg.destination, leg.port, leg.interface, true, joined_for)?;
        net::enable_rx_timestamps(&socket);
        let membership = if ssm {
            Membership::joined_from(leg.destination, leg.interface, &allowed, &how)
        } else {
            Membership::joined(leg.destination, leg.interface)
        };
        Ok((
            LegSocket {
                socket,
                membership,
                allowed,
                ssm,
                away_since: None,
                failing: false,
                join_failing: false,
            },
            how.warning,
        ))
    }

    /// Whether a packet from `addressing` is left out for its source (see
    /// [`ReceiveSession::start_from`]).
    fn foreign(&self, addressing: &net::Addressing) -> bool {
        !self.allowed.is_empty()
            && addressing
                .source
                .is_none_or(|source| self.allowed.binary_search(source.ip()).is_err())
    }

    /// Tells `failure` when a join again starts or stops failing.
    fn note_join(&mut self, failure: &Mutex<Option<String>>) {
        if self.membership.join_failed() != self.join_failing {
            self.join_failing = self.membership.join_failed();
            if self.join_failing || !self.failing {
                *recover(failure) = self.membership.join_failure();
            }
        }
    }

    /// Tells `failure` when reads start or stop failing: `failed`, the
    /// error of a read that failed other than by timing out.
    fn note_read(&mut self, failed: Option<String>, failure: &Mutex<Option<String>>) {
        if failed.is_some() || self.failing {
            self.failing = failed.is_some();
            *recover(failure) = failed.or_else(|| {
                self.join_failing
                    .then(|| self.membership.join_failure())
                    .flatten()
            });
        }
    }
}

/// One stream being received. It stops when dropped; audio already
/// received stays readable through any reader taken from it.
///
/// A stream timed by PTP is read with the media clock offset its
/// description gives, through a [`MediaAnchor`] (see [`crate::anchor`]):
/// when its packets' transits become impossible with the clock locked (a
/// sender that restarted on a new offset), the session holds playback,
/// reads the description again from where it came from (see
/// [`ReceiveSession::start_described`]) and re-anchors on it. What it
/// noticed is told by [`ReceiveSession::events`].
pub struct ReceiveSession {
    timing: Timing,
    /// What it is timed by now, if retimed since the start (`RETIMED_*`;
    /// see [`ReceiveSession::timing_now`]).
    timing_now: Arc<AtomicU8>,
    clock: Arc<dyn ClockSource>,
    media: MediaClock,
    anchor: MediaAnchor,
    events: Arc<Mutex<EventLog>>,
    ended: Arc<Mutex<Option<String>>>,
    read_behind_frames: u32,
    reader: RingReader,
    receiver: Arc<Mutex<Receiver>>,
    counts: CountsReader,
    running_late: Arc<AtomicU32>,
    settled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,
    last_packet: Arc<AtomicI64>,
    /// Packets left out for their source (see [`ReceiveSession::start_from`]).
    foreign: Arc<AtomicU64>,
    /// See [`ReceiveSession::dropped_descriptions`].
    dropped_descriptions: Arc<AtomicU64>,
    /// See [`ReceiveSession::refused_source_lists`]: those the receiving
    /// thread refused, and those the description's own thread did.
    refused_sources: Arc<AtomicU64>,
    refused_described: Arc<AtomicU64>,
    /// See [`ReceiveSession::source_warning`].
    source_warning: Arc<Mutex<Option<String>>>,
    /// Whether the receiving thread got real-time scheduling: unknown
    /// until it has asked (see [`ReceiveSession::realtime`]).
    realtime: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl ReceiveSession {
    /// Joins the stream on the interface and starts receiving it. A stream
    /// of more than [`MAX_CHANNELS`] channels is refused (InvalidInput).
    ///
    /// The PTP service is one in the stream's PTP domain, if the caller
    /// has one. What the stream is timed by is decided here, once, from
    /// the state of that service at this moment: a caller that wants to
    /// give it time to lock waits before calling.
    ///
    /// The description is taken to have been given once: see
    /// [`ReceiveSession::start_described`] for one that can be read again.
    pub fn start(
        interface: Ipv4Addr,
        stream: &StreamInfo,
        ptp: Option<Arc<PtpService>>,
        options: ReceiveOptions,
    ) -> io::Result<ReceiveSession> {
        Self::start_described(interface, stream, ptp, options, DescriptionSource::Fixed)
    }

    /// As [`ReceiveSession::start`], taking only packets whose source
    /// address is `only_from`: any other packet sent to the stream's group
    /// and port is left out before the receiver sees it (it is not counted
    /// in [`ReceiveSession::counts`], not even as another sender), and
    /// counted in [`ReceiveSession::foreign_packets`]. The port it came
    /// from is not looked at. A packet whose source the system does not
    /// give is left out too. The stream is judged as [`ReceiveSession::start`]
    /// judges it (its description given once, not read again): held while
    /// its timestamps are impossible, and after a sleep until checked.
    pub fn start_from(
        interface: Ipv4Addr,
        stream: &StreamInfo,
        ptp: Option<Arc<PtpService>>,
        options: ReceiveOptions,
        only_from: Ipv4Addr,
    ) -> io::Result<ReceiveSession> {
        let check = SourceCheck {
            allowed: vec![only_from],
            join: false,
        };
        Self::start_checked(
            &[Leg::of(interface, stream, check)],
            stream,
            &MediaClockKind::from_stream(stream),
            ptp,
            options,
            DescriptionSource::Fixed,
        )
    }

    /// As [`ReceiveSession::start_described`], for a stream whose
    /// description has an include-mode source filter naming `sources`
    /// ([`paradiso_proto::sdp::Sdp::include_sources`] reads them): the
    /// group is joined for those sources only (IGMPv3 `IP_ADD_SOURCE_MEMBERSHIP`,
    /// so a network that honours it delivers nothing from other sources),
    /// and packets from any other address are left out on arrival as well,
    /// counted in [`ReceiveSession::foreign_packets`]. With no sources
    /// this is [`ReceiveSession::start_described`].
    ///
    /// If the system refuses the join for the sources (or there are more
    /// than [`net::MAX_SSM_SOURCES`]) the group is joined for any source
    /// and the check on arrival is all there is; [`ReceiveSession::source_warning`]
    /// says so. A description read again (see [`DescriptionSource`]) that
    /// names other sources makes the session leave the old ones and join
    /// the new, when it was announced from one of the sources, old or
    /// new, or fetched from the device (RTSP): see
    /// [`ReceiveEvent::SourcesFollowed`]. That happens only for a stream
    /// whose description is read again: one timed by PTP, or one timed
    /// from its packets because its media clock is not derived from PTP
    /// (see [`ReceiveSession::start_with`]). On a unicast address there is
    /// no group: the new sources are only taken.
    pub fn start_filtered(
        interface: Ipv4Addr,
        stream: &StreamInfo,
        ptp: Option<Arc<PtpService>>,
        options: ReceiveOptions,
        source: DescriptionSource,
        sources: &[Ipv4Addr],
    ) -> io::Result<ReceiveSession> {
        Self::start_with(
            ReceiveTarget::one(interface, stream),
            ReceiveClock::Ptp(ptp),
            options,
            StreamDescription::of(stream)
                .read_again_from(source)
                .sources(sources.to_vec()),
        )
    }

    /// [`ReceiveSession::start`], told where the stream's description came
    /// from, so that it can be read again when the stream's timestamps stop
    /// agreeing with it: its SAP announcements are listened to on
    /// `interface` from the start (a changed one is looked at as it comes),
    /// or its device is asked over RTSP. With [`DescriptionSource::Fixed`]
    /// nothing is read again, and playback stays held until the timestamps
    /// agree with the description by themselves. Only a stream timed by
    /// PTP is judged so; one timed from its own packets has no offset.
    pub fn start_described(
        interface: Ipv4Addr,
        stream: &StreamInfo,
        ptp: Option<Arc<PtpService>>,
        options: ReceiveOptions,
        source: DescriptionSource,
    ) -> io::Result<ReceiveSession> {
        Self::start_with(
            ReceiveTarget::one(interface, stream),
            ReceiveClock::Ptp(ptp),
            options,
            StreamDescription::of(stream).read_again_from(source),
        )
    }

    /// Receives a stream timed by `clock`, taken to be the PTP clock the
    /// stream names: for a host that follows PTP by other means than a
    /// [`PtpService`]. Whether it is locked, and its jitter, are the
    /// host's to judge; its steps are not known here (see
    /// [`crate::anchor`]). Otherwise as
    /// [`ReceiveSession::start_described`]; with `options.stream_clock` the
    /// stream is timed from its own packets instead, as there.
    pub fn start_timed_by(
        interface: Ipv4Addr,
        stream: &StreamInfo,
        clock: Arc<dyn ClockSource>,
        options: ReceiveOptions,
        source: DescriptionSource,
    ) -> io::Result<ReceiveSession> {
        Self::start_with(
            ReceiveTarget::one(interface, stream),
            ReceiveClock::Host(clock),
            options,
            StreamDescription::of(stream).read_again_from(source),
        )
    }

    /// The general form of the constructors above: the stream, the clock
    /// it may be timed by, and what its description says
    /// ([`StreamDescription`]: where it can be read again, the sources its
    /// source filter allows, and its media clock, which a [`StreamInfo`]
    /// alone cannot say).
    ///
    /// A stream whose media clock is not derived from PTP
    /// ([`MediaClockKind::Sender`], or a form not known,
    /// [`MediaClockKind::Other`]) is timed from its own packets
    /// ([`Why::SenderMediaClock`], [`Why::OtherMediaClock`]), never by PTP
    /// at an offset, even when its description names a PTP clock. Its
    /// description is still read again, and one taken under the usual
    /// rule (see [`crate::anchor`]) that says its media clock is derived
    /// from PTP again times it by `clock` from then; the reverse holds for
    /// a stream timed by PTP. [`MediaClockKind::Direct`] and
    /// [`MediaClockKind::Unstated`] are timed as before: by PTP, at the
    /// stream's offset or 0.
    ///
    /// A unicast destination that is not one of this machine's addresses is
    /// said at the start ([`ReceiveEvent::NotThisMachinesAddress`]): the
    /// stream's port is bound on every address of the machine, so the
    /// stream is received if it is sent here all the same.
    pub fn start_with(
        target: ReceiveTarget,
        clock: ReceiveClock,
        options: ReceiveOptions,
        description: StreamDescription,
    ) -> io::Result<ReceiveSession> {
        let ReceiveTarget { interface, stream } = target;
        let stream = &stream;
        let StreamDescription {
            source,
            media_clock,
            sources,
            too_many_sources,
        } = description;
        let count = too_many_sources.unwrap_or(sources.len());
        let Some(sources) = source_list(sources).filter(|_| too_many_sources.is_none()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the description names {count} sources; at most {MAX_SOURCES} are taken"),
            ));
        };
        let check = SourceCheck {
            join: !sources.is_empty(),
            allowed: sources,
        };
        let legs = [Leg::of(interface, stream, check)];
        match clock {
            ReceiveClock::Ptp(ptp) => {
                Self::start_checked(&legs, stream, &media_clock, ptp, options, source)
            }
            ReceiveClock::Host(clock) => {
                Self::refuse_wide(stream)?;
                let (timing, timed_by) = if options.stream_clock {
                    (Timing::Stream { why: Why::Asked }, None)
                } else if !media_clock.follows_reference() {
                    (
                        Timing::Stream {
                            why: Why::from_media_clock(&media_clock),
                        },
                        Some((clock, None)),
                    )
                } else {
                    (Timing::Ptp, Some((clock, None)))
                };
                Self::launch(
                    &legs,
                    stream,
                    &media_clock,
                    timed_by,
                    timing,
                    options,
                    source,
                )
            }
        }
    }

    fn start_checked(
        legs: &[Leg],
        stream: &StreamInfo,
        media_clock: &MediaClockKind,
        ptp: Option<Arc<PtpService>>,
        options: ReceiveOptions,
        source: DescriptionSource,
    ) -> io::Result<ReceiveSession> {
        Self::refuse_wide(stream)?;
        // The stream's timestamps mean something only against the clock it
        // names. Where that clock cannot be had, or cannot be trusted (over
        // Wi-Fi, say), the stream is timed from its own packets instead.
        let names_ptp = match stream.ref_clock {
            // PTP in another domain than the service's is another clock
            // (AES67 clause 8.2). The grandmaster it names is not compared:
            // within a domain the service follows whichever master the
            // network elects, and 8.2 lets a receiver take the stream.
            RefClock::Ptp { domain, .. } => ptp.as_ref().is_none_or(|ptp| ptp.domain() == domain),
            // Accepted whatever the grandmaster followed announces. 8.2
            // connects on traceability only when both ends are traceable,
            // but checking it here would silence streams that play right
            // today: on a one-grandmaster LAN during a GNSS loss before
            // senders re-announce, and from senders whose `traceable` line
            // is stale. It waits for detection of a synchronisation failure.
            RefClock::PtpTraceable => true,
            _ => false,
        };
        let ptp = ptp.filter(|_| names_ptp && !options.stream_clock);
        let locked = ptp.as_ref().is_some_and(|ptp| ptp.clock().is_some());
        let jitter_ns = ptp
            .as_ref()
            .map_or(0.0, |ptp| ptp.status().follower.jitter_ns);
        let timing = if !media_clock.follows_reference() && !options.stream_clock {
            Timing::Stream {
                why: Why::from_media_clock(media_clock),
            }
        } else {
            choose_timing(options.stream_clock, names_ptp, locked, jitter_ns)
        };
        // A stream timed from its packets for its media clock keeps the
        // PTP service, to be timed by should its description change.
        let timed_by = match ptp {
            Some(ptp)
                if matches!(
                    timing,
                    Timing::Ptp
                        | Timing::Stream {
                            why: Why::SenderMediaClock | Why::OtherMediaClock
                        }
                ) =>
            {
                Some((ptp.clone() as Arc<dyn ClockSource>, Some(ptp)))
            }
            _ => None,
        };
        Self::launch(legs, stream, media_clock, timed_by, timing, options, source)
    }

    fn refuse_wide(stream: &StreamInfo) -> io::Result<()> {
        use paradiso_proto::sdp::{ring_bytes, MAX_RING_BYTES, MAX_SAMPLE_RATE};
        if stream.sample_rate > MAX_SAMPLE_RATE
            || ring_bytes(stream.sample_rate, stream.channels) > MAX_RING_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the stream is over the limit: {} Hz and {} channels (at most \
                     {MAX_SAMPLE_RATE} Hz, and {} MiB of receive buffer)",
                    stream.sample_rate,
                    stream.channels,
                    MAX_RING_BYTES >> 20
                ),
            ));
        }
        if stream.channels > MAX_CHANNELS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the stream has {} channels; at most {MAX_CHANNELS} are received",
                    stream.channels
                ),
            ));
        }
        Ok(())
    }

    /// Starts receiving `stream` on `legs`: one, until a session merges
    /// the copies that come over two (see [`crate::merge`]).
    fn launch(
        legs: &[Leg],
        stream: &StreamInfo,
        media_clock: &MediaClockKind,
        timed_by: Option<TimedBy>,
        timing: Timing,
        options: ReceiveOptions,
        source: DescriptionSource,
    ) -> io::Result<ReceiveSession> {
        let [first] = legs else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} legs given; a stream is received on one", legs.len()),
            ));
        };
        let interface = first.interface;
        let rate = stream.sample_rate;
        let ms_to_frames = |ms: f64| (ms * rate as f64 / 1000.0).round() as u32;
        let stream_timed = matches!(timing, Timing::Stream { .. });
        // Timed from its packets for its media clock: its description is
        // still read again, as one timed by PTP is, for if that changes.
        let sender_timed = matches!(
            timing,
            Timing::Stream {
                why: Why::SenderMediaClock | Why::OtherMediaClock
            }
        );
        let watched = !stream_timed || sender_timed;

        // The clock playback and a recording ask for the time. Recovered
        // from the stream, it counts in the stream's own timestamps.
        let recovered = Arc::new(SharedStreamClock::new());
        let settled = Arc::new(AtomicBool::new(false));
        // How late packets have been running, in frames, for playback to
        // allow.
        let running_late = Arc::new(AtomicU32::new(0));
        // The PTP service, when there is one, says when its time steps.
        let (ptp_clock, status) = match timed_by {
            Some((clock, ptp)) => (Some(clock), ptp),
            None => (None, None),
        };
        let media = MediaClock {
            sample_rate: rate,
            offset: if stream_timed {
                0
            } else {
                stream.media_clock_offset.unwrap_or(0)
            },
        };
        let clock = Arc::new(SessionClock {
            ptp: ptp_clock.clone(),
            recovered: recovered.clone(),
            arrival: AtomicBool::new(stream_timed),
        });
        // Retimed since the start (see `RETIMED_*`), written by the
        // receiving thread without a lock.
        let timing_now = Arc::new(AtomicU8::new(RETIMED_NOT));
        // A recording has no need to be prompt, so over Wi-Fi it reads
        // well behind.
        let read_behind_frames =
            options
                .read_behind_frames
                .unwrap_or(ms_to_frames(if stream_timed {
                    STREAM_RECORD_BEHIND_MS
                } else {
                    NETWORK_ALLOWANCE_MS
                }));

        let receiver = Receiver::new(ReceiverConfig {
            payload_type: stream.payload_type,
            encoding: stream.encoding,
            channels: stream.channels as usize,
            sample_rate: rate,
            // Twice the furthest the playout offset can be raised to, which
            // is further when the stream is timed from its own packets.
            capacity_frames: (rate as usize / if stream_timed { 1 } else { 2 })
                .max(read_behind_frames as usize * 2),
        });
        // Audio is read without this lock, and the counts can be; it
        // guards only the old counters.
        let reader = receiver.reader();
        let counts = receiver.counts_reader();
        let receiver = Arc::new(Mutex::new(receiver));

        // Each leg's socket, opened and its group joined; the sources
        // warned of are the first leg's.
        let mut leg_sockets = Vec::with_capacity(legs.len());
        let mut warning = None;
        for leg in legs {
            let (leg_socket, said) = LegSocket::open(leg)?;
            if leg_sockets.is_empty() {
                warning = said;
            }
            leg_sockets.push(leg_socket);
        }
        let source_warning = Arc::new(Mutex::new(warning));
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let last_packet = Arc::new(AtomicI64::new(NO_PACKET));
        let foreign = Arc::new(AtomicU64::new(0));
        let realtime = Arc::new(AtomicU32::new(REALTIME_UNKNOWN));
        // A stream timed by PTP watches the record of sleeps its clock
        // reads: after one, its playout holds until it has been checked
        // against the clock again.
        let mut sleeps = watched.then(|| {
            status
                .as_ref()
                .map_or_else(sleep::monitor, |ptp| ptp.sleep_monitor())
                .cursor()
        });
        let mut writer = match &sleeps {
            Some(cursor) => AnchorWriter::watching(media.offset, cursor),
            None => AnchorWriter::new(media.offset),
        };
        let anchor = writer.reader();
        let events = Arc::new(Mutex::new(EventLog::default()));
        // A unicast stream is received on whatever address of this machine
        // it is sent to; one described as sent to another machine is said.
        if !stream.destination.is_multicast() && !crate::link::address_assigned(stream.destination)
        {
            recover(&events).push(ReceiveEvent::NotThisMachinesAddress {
                address: stream.destination,
            });
        }
        let ended = Arc::new(Mutex::new(None));
        // Only a stream timed by PTP has an offset to judge; one timed from
        // its packets for its media clock is watched for its description.
        let (mut reanchoring, watch) = if !watched {
            (None, None)
        } else {
            // Whether the PTP time can be trusted to time the stream by,
            // judged where waiting is allowed (see `ptp_trusted`).
            let trust: Option<Trust> = ptp_clock.clone().map(|clock| {
                let status = status.clone();
                Arc::new(move || ptp_trusted(Some(clock.as_ref()), status.as_deref())) as Trust
            });
            let watch = match DescriptionWatch::start_trusting(interface, &source, stream, trust) {
                Ok(watch) => Some(watch),
                Err(error) => {
                    recover(&events).push(ReceiveEvent::DescriptionFailed {
                        error: format!("cannot listen for it ({error})"),
                    });
                    None
                }
            };
            let kind = watch.as_ref().map_or(SourceKind::Fixed, |w| w.kind());
            (
                Some(Reanchoring::new_clocked(
                    stream,
                    media_clock.clone(),
                    stream_timed,
                    kind,
                    read_behind_frames,
                )),
                watch,
            )
        };
        let dropped_descriptions = watch
            .as_ref()
            .map_or_else(|| Arc::new(AtomicU64::new(0)), |w| w.dropped());
        let refused_sources = Arc::new(AtomicU64::new(0));
        let refused_described = watch
            .as_ref()
            .map_or_else(|| Arc::new(AtomicU64::new(0)), |w| w.refused());
        let thread = {
            let refused_sources = refused_sources.clone();
            let foreign = foreign.clone();
            let source_warning = source_warning.clone();
            let mut legs = leg_sockets;
            let realtime = realtime.clone();
            let events = events.clone();
            let ended = ended.clone();
            let failure = failure.clone();
            let last_packet = last_packet.clone();
            let receiver = receiver.clone();
            let clock = clock.clone();
            let timing_now = timing_now.clone();
            let settled = settled.clone();
            let running_late = running_late.clone();
            let stop = stop.clone();
            let mut recovering = stream_timed.then(|| StreamClock::new(rate, options.hold_delay));
            // Made here, reset when it is needed again: the receiving
            // thread does not allocate when a stream is retimed.
            // One of the two always holds a clock.
            let mut spare = (!stream_timed).then(|| StreamClock::new(rate, options.hold_delay));
            std::thread::Builder::new()
                .name("rtp-receive".into())
                .spawn(move || {
                    // Woken promptly, so a packet is in the ring well
                    // before the sound card needs it.
                    let promoted = crate::realtime::promote_current_thread(1_000_000, 100_000);
                    realtime.store(promoted as u32, Ordering::Relaxed);
                    let mut buf = [0u8; RECEIVE_BUFFER_BYTES];
                    let mut media = media;
                    let mut generation = 0;
                    let mut noticed = Vec::new();
                    // What the session's anchor is told to do; whether to
                    // end the session.
                    let mut act = |actions: Vec<Action>,
                                   media: &mut MediaClock,
                                   recovering: &mut Option<StreamClock>|
                     -> bool {
                        for action in actions {
                            match action {
                                Action::Request => {
                                    if let Some(watch) = &watch {
                                        watch.request();
                                    }
                                }
                                Action::Hold(offset) => {
                                    media.offset = offset;
                                    writer.hold(offset);
                                }
                                Action::Reanchor(offset) => {
                                    media.offset = offset;
                                    writer.reanchor(offset);
                                }
                                Action::End(reason) => {
                                    *recover(&ended) = Some(reason);
                                    return true;
                                }
                                Action::Checked(sleeps) => writer.checked(sleeps),
                                Action::Away(away) => writer.set_away(away),
                                Action::Retime(retime) => {
                                    // Held while the clock changes, then
                                    // played afresh: a playout jumps to
                                    // its new target on the new epoch.
                                    writer.hold(media.offset);
                                    let (arrival, offset) = match retime {
                                        Retime::Arrival(_) => (true, 0),
                                        Retime::Ptp(offset) => (false, offset),
                                    };
                                    if arrival {
                                        recovered.publish(None);
                                        if recovering.is_none() {
                                            *recovering = spare.take();
                                        }
                                        match recovering {
                                            Some(clock) => clock.reset(),
                                            None => {
                                                *recovering =
                                                    Some(StreamClock::new(rate, options.hold_delay))
                                            }
                                        }
                                    } else if let Some(clock) = recovering.take() {
                                        spare = Some(clock);
                                    }
                                    running_late.store(0, Ordering::Relaxed);
                                    settled.store(false, Ordering::Relaxed);
                                    clock.arrival.store(arrival, Ordering::Release);
                                    timing_now.store(
                                        match retime {
                                            Retime::Arrival(Why::SenderMediaClock) => {
                                                RETIMED_SENDER
                                            }
                                            Retime::Arrival(_) => RETIMED_OTHER,
                                            Retime::Ptp(_) => RETIMED_PTP,
                                        },
                                        Ordering::Release,
                                    );
                                    media.offset = offset;
                                    writer.reanchor(offset);
                                }
                            }
                        }
                        false
                    };
                    let mut told_sender = None;
                    'receiving: while !stop.load(Ordering::Relaxed) {
                        if let Some(reanchoring) = &mut reanchoring {
                            let now = net::local_now_ns();
                            let mut actions = reanchoring.tick(now, &mut noticed);
                            // Its sender's announcements have their own
                            // place among those waiting (see `redescribe`).
                            if let (Some(watch), Some(sender)) = (&watch, reanchoring.sender()) {
                                // Never waits: if the watch's thread holds
                                // the place just now, again next pass.
                                if told_sender != Some(sender) && watch.try_vouch(sender) {
                                    told_sender = Some(sender);
                                }
                            }
                            while let Some((from, found, kind)) =
                                watch.as_ref().and_then(|w| w.take())
                            {
                                if found.is_ok() {
                                    // Judged on the watch's thread as the
                                    // description was read: the PTP
                                    // service's status takes a lock.
                                    reanchoring.set_ptp_ready(
                                        watch.as_ref().is_some_and(|w| w.ptp_trusted()),
                                    );
                                }
                                actions.extend(match found {
                                    Ok(found) => reanchoring.described_clocked(
                                        now,
                                        from,
                                        Ok(found),
                                        kind,
                                        &mut noticed,
                                    ),
                                    Err(Unreadable::Failed(error)) => {
                                        reanchoring.described(now, from, Err(error), &mut noticed)
                                    }
                                    Err(Unreadable::Protected(said)) => reanchoring
                                        .described_protected(now, from, said, &mut noticed),
                                });
                            }
                            {
                                let end = act(actions, &mut media, &mut recovering);
                                for event in noticed.drain(..) {
                                    recover(&events).push(event);
                                }
                                if end {
                                    break 'receiving;
                                }
                            }
                        }
                        // A description read again that names other
                        // sources: the group is joined for them, on the
                        // leg the description is watched on.
                        let watched_leg = &mut legs[0];
                        if watched_leg.ssm {
                            while let Some((from, sources)) =
                                watch.as_ref().and_then(|w| w.take_sources())
                            {
                                follow_sources(
                                    reanchoring.as_ref(),
                                    &mut watched_leg.membership,
                                    &watched_leg.socket,
                                    &mut watched_leg.allowed,
                                    &source_warning,
                                    &events,
                                    &refused_sources,
                                    from,
                                    sources,
                                );
                            }
                        }
                        // At most once a second: is the interface still
                        // there? Gone, the playout holds and the gap is
                        // not loss; back, the group is joined again.
                        let now = net::local_now_ns();
                        for leg in &mut legs {
                            if let Some(change) = leg.membership.poll(&leg.socket, now) {
                                let away = change == LinkChange::Gone;
                                recover(&receiver).note_away(now);
                                recover(&events).push(match change {
                                    LinkChange::Gone => ReceiveEvent::InterfaceGone,
                                    LinkChange::Back => ReceiveEvent::InterfaceBack {
                                        away_ns: leg.away_since.map_or(0, |since| now - since),
                                    },
                                });
                                leg.away_since = away.then_some(now);
                                act(vec![Action::Away(away)], &mut media, &mut recovering);
                            }
                            leg.note_join(&failure);
                        }
                        // The leg read from: the only one.
                        let leg = &mut legs[0];
                        // With where it came from: an announcement of the
                        // stream is acted on only from its sender's address.
                        let result = net::recv_addressed(&leg.socket, &mut buf);
                        // The machine slept: told before the first packet
                        // after it is counted (the gap is the sleep's, not
                        // loss), and the stream checked again once the
                        // clock has a time after it.
                        // Whether a sleep was still being recorded after
                        // the wait for it: this packet is then not timed.
                        let mut doubtful = false;
                        if let (Some(cursor), Some(reanchoring)) = (&mut sleeps, &mut reanchoring) {
                            let mut told = cursor.check();
                            // One being recorded by another thread this
                            // moment (a few atomic operations): waited
                            // for, so that no packet read after the sleep
                            // goes by as if before it. A bounded wait: a
                            // recorder descheduled mid-record does not
                            // stall the stream; this packet's transit is
                            // left out instead, as the PTP service leaves
                            // out its message.
                            let mut waits = 0;
                            while told.is_none() && cursor.recording() {
                                if waits == RECORDING_WAITS {
                                    doubtful = true;
                                    break;
                                }
                                waits += 1;
                                std::thread::yield_now();
                                told = cursor.check();
                            }
                            if let Some(slept_ns) = told {
                                let woke = net::local_now_ns();
                                recover(&receiver).note_sleep(woke);
                                reanchoring.resumed(woke, cursor.seen(), slept_ns, &mut noticed);
                            }
                        }
                        // A read that timed out did not fail: the socket
                        // works, and the stream is only silent.
                        // Nor did one that failed for one datagram only
                        // (Windows: too long for the buffer, or a stale
                        // ICMP report).
                        let failed = match &result {
                            Err(error)
                                if !net::is_timeout(error) && !net::is_datagram_error(error) =>
                            {
                                Some(error.to_string())
                            }
                            _ => None,
                        };
                        leg.note_read(failed, &failure);
                        let (received, addressing) = match result {
                            // Left out for its source (see `start_from`).
                            Ok((_, addressing)) if leg.foreign(&addressing) => {
                                foreign.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            Ok(received) => received,
                            Err(error) if net::is_timeout(&error) => continue,
                            // Read again at once: a pause per datagram
                            // would let a stream of long ones silence the
                            // stream. A long one is refused, as below.
                            Err(error) if net::is_datagram_error(&error) => {
                                if net::is_too_long(&error) {
                                    recover(&receiver).count_rejected();
                                }
                                continue;
                            }
                            Err(_) => {
                                // Not a spin: a socket that stays broken is
                                // asked again every 50 ms.
                                std::thread::sleep(Duration::from_millis(50));
                                continue;
                            }
                        };
                        let (length, arrival) = (received.length, received.arrival_ns);
                        if length >= buf.len() {
                            // Longer than any datagram taken: cut short
                            // by the read, so refused rather than taken as
                            // a shorter packet.
                            recover(&receiver).count_rejected();
                            continue;
                        }
                        // After a sleep, no transit until the PTP service
                        // has acted on it and is locked again: its time
                        // before that is from before the sleep.
                        let clocked = reanchoring
                            .as_ref()
                            .and_then(Reanchoring::resuming)
                            .is_none_or(|sleeps| {
                                status.as_ref().is_none_or(|ptp| {
                                    ptp.try_status_snapshot().is_some_and(|snapshot| {
                                        snapshot.locked && snapshot.resumes >= sleeps
                                    })
                                })
                            });
                        // Played from its packets' arrival, the stream's
                        // own clock says the time, and no transit is
                        // judged; by PTP, as ever.
                        let arrival_timed = clock.arrival.load(Ordering::Relaxed);
                        let arrival_timestamp = if arrival_timed {
                            recovered.clock()
                        } else {
                            clock.clock().filter(|_| clocked && !doubtful)
                        }
                        .map(|model| media.timestamp_at(model.ptp_ns(arrival)));
                        let (taken, restarted) = {
                            let mut receiver = recover(&receiver);
                            let before = receiver.counts();
                            let taken = receiver.push(&buf[..length], arrival, arrival_timestamp);
                            let after = receiver.counts();
                            (taken, restarts_between(&before, &after))
                        };
                        if matches!(taken, Ok(Some(_))) {
                            last_packet.store(arrival, Ordering::Relaxed);
                        }
                        if let Some(reanchoring) = &mut reanchoring {
                            let mut actions = Vec::new();
                            for kind in restarted {
                                actions.extend(reanchoring.restarted(arrival, kind, &mut noticed));
                            }
                            if let Ok(Some(timestamp)) = taken {
                                // A sleep is told above, from the record the
                                // PTP service reads too.
                                if let Some(snapshot) =
                                    status.as_ref().and_then(|ptp| ptp.try_status_snapshot())
                                {
                                    generation = snapshot.generation;
                                }
                                // Played from arrival: the transit by PTP
                                // (at offset 0, where `media` is), for a
                                // description that asks for PTP again.
                                let by_ptp = if arrival_timed {
                                    ptp_clock
                                        .as_ref()
                                        .and_then(|c| c.clock())
                                        .filter(|_| clocked && !doubtful)
                                        .map(|model| media.timestamp_at(model.ptp_ns(arrival)))
                                } else {
                                    arrival_timestamp
                                };
                                let transit = by_ptp.map(|now| now.wrapping_sub(timestamp) as i32);
                                actions.extend(reanchoring.packet(
                                    arrival,
                                    transit,
                                    generation,
                                    addressing.source.map(|source| IpAddr::V4(*source.ip())),
                                    &mut noticed,
                                ));
                            }
                            let end = act(actions, &mut media, &mut recovering);
                            for event in noticed.drain(..) {
                                recover(&events).push(event);
                            }
                            if end {
                                break 'receiving;
                            }
                        }
                        if let (Some(recovering), Ok(Some(timestamp))) = (&mut recovering, taken) {
                            if recovering.packet(arrival, timestamp) {
                                recovered.publish(recovering.model());
                                settled.store(recovering.settled(), Ordering::Relaxed);
                                let late = recovering.lateness_ns() * rate as i64 / 1_000_000_000;
                                running_late.store(late as u32, Ordering::Relaxed);
                            }
                        }
                    }
                })?
        };

        Ok(ReceiveSession {
            timing,
            timing_now,
            clock,
            media,
            anchor,
            events,
            ended,
            read_behind_frames,
            reader,
            receiver,
            counts,
            running_late,
            settled,
            stop,
            failure,
            last_packet,
            foreign,
            dropped_descriptions,
            refused_sources,
            refused_described,
            source_warning,
            realtime,
            thread: Some(thread),
        })
    }

    /// What the stream is timed by, as chosen when the session started.
    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    /// What the stream is timed by now: as [`ReceiveSession::timing`],
    /// unless a description read again changed its media clock to or from
    /// the sender's own (see [`ReceiveSession::start_with`] and
    /// [`ReceiveEvent::RetimedFromPackets`]).
    pub fn timing_now(&self) -> Timing {
        match self.timing_now.load(Ordering::Acquire) {
            RETIMED_PTP => Timing::Ptp,
            RETIMED_SENDER => Timing::Stream {
                why: Why::SenderMediaClock,
            },
            RETIMED_OTHER => Timing::Stream {
                why: Why::OtherMediaClock,
            },
            _ => self.timing.clone(),
        }
    }

    /// Whether it was timed from its own packets when the session started.
    pub fn stream_timed(&self) -> bool {
        matches!(self.timing, Timing::Stream { .. })
    }

    /// The clock to ask for the time when playing or recording.
    pub fn clock(&self) -> Arc<dyn ClockSource> {
        self.clock.clone()
    }

    /// Turns that clock's time into the stream's timestamps, with the
    /// media clock offset in use now (see [`ReceiveSession::anchor`]).
    pub fn media(&self) -> MediaClock {
        MediaClock {
            offset: self.anchor.read().offset,
            ..self.media
        }
    }

    /// The media clock offset in use, whether playback is held, and how
    /// many times the stream was re-anchored, for whoever plays it: read
    /// without a lock, a sound card's callback included. For a stream
    /// timed from its own packets it stays at offset 0, playing.
    pub fn anchor(&self) -> MediaAnchor {
        self.anchor.clone()
    }

    /// What the session noticed about its stream since `*cursor` (sender
    /// restarts, timestamps that stopped agreeing with the description,
    /// the description read again, re-anchors), oldest first, moving
    /// `*cursor` past them; start a cursor at 0. The last 256 are kept.
    pub fn events(&self, cursor: &mut u64) -> Vec<ReceiveEvent> {
        let log = recover(&self.events);
        let skip = cursor.saturating_sub(log.first) as usize;
        let taken: Vec<ReceiveEvent> = log.events.iter().skip(skip).cloned().collect();
        *cursor = log.first + log.events.len() as u64;
        taken
    }

    /// Why the session ended by itself, if it did: its description,
    /// read again, no longer describes the stream it was playing (another
    /// format, address or clock). Its thread has stopped then.
    pub fn ended(&self) -> Option<String> {
        recover(&self.ended).clone()
    }

    /// How far behind the clock a recording reads the stream, in frames.
    pub fn read_behind_frames(&self) -> u32 {
        self.read_behind_frames
    }

    /// Reads the audio received.
    pub fn reader(&self) -> RingReader {
        self.reader.clone()
    }

    /// How late packets have been running, in frames, kept up to date.
    pub fn running_late(&self) -> Arc<AtomicU32> {
        self.running_late.clone()
    }

    /// Whether a clock recovered from the stream has settled.
    pub fn settled(&self) -> bool {
        self.settled.load(Ordering::Relaxed)
    }

    /// What has arrived so far. Takes the lock the receiving thread takes
    /// for each packet; [`ReceiveSession::counts`] does not.
    pub fn stats(&self) -> ReceiverStats {
        recover(&self.receiver).stats()
    }

    /// What has arrived so far, with loss, lateness, duplicates and the
    /// sender's restarts told apart (see [`ReceiveCounts`]). Read without
    /// the lock the receiving thread takes for each packet: the thread
    /// publishes the counts after each packet and this reads the last set
    /// whole, never waiting for that thread.
    pub fn counts(&self) -> ReceiveCounts {
        self.counts.read()
    }

    /// A reader of [`ReceiveSession::counts`] to keep on another thread;
    /// it goes on working after the session is dropped (the counts then
    /// stay as they were).
    pub fn counts_reader(&self) -> CountsReader {
        self.counts.clone()
    }

    /// The earliest and latest packets since last asked, in frames.
    pub fn take_transit(&self) -> Option<(i32, i32)> {
        recover(&self.receiver).take_transit()
    }

    /// How the session is doing: stopped once its thread has ended, for
    /// any reason (a panic in it included), failing while the last read
    /// from the network failed other than by timing out, or while joining
    /// the stream's group again after the interface came back fails (see
    /// [`crate::link::Membership::join_failure`]).
    pub fn health(&self) -> Health {
        if self
            .thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
        {
            return Health::Stopped;
        }
        match recover(&self.failure).clone() {
            Some(error) => Health::Failing { error },
            None => Health::Running,
        }
    }

    /// Whether the thread that receives the stream was given real-time
    /// scheduling, as a sender's thread asks for it
    /// ([`crate::realtime::promote_current_thread`]: time-constraint
    /// scheduling on macOS, `SCHED_FIFO` on Linux): `None` until it has
    /// asked, just after the session starts. Refused, it runs at ordinary
    /// priority, and a busy machine wakes it late: its packets are stamped
    /// by the kernel all the same where the system stamps them (see
    /// [`crate::net::enable_rx_timestamps`]), but they reach the ring
    /// later.
    pub fn realtime(&self) -> Option<bool> {
        match self.realtime.load(Ordering::Relaxed) {
            REALTIME_UNKNOWN => None,
            given => Some(given == 1),
        }
    }

    /// Packets left out because they came from another address than the
    /// one [`ReceiveSession::start_from`] was given; 0 for a session made
    /// any other way.
    pub fn foreign_packets(&self) -> u64 {
        self.foreign.load(Ordering::Relaxed)
    }

    /// Descriptions read again (SAP or RTSP) that were dropped unread: one
    /// replaced by a newer one from the same address before the receiving
    /// thread took it (it takes them at most 50 ms apart), or one from an
    /// address other than the stream's sender while 4 other addresses'
    /// wait (taken at its next repeat). The stream's own sender's newest
    /// always has a place. Rises only under a flood of changed
    /// announcements, or when the receiving thread is held up.
    pub fn dropped_descriptions(&self) -> u64 {
        self.dropped_descriptions.load(Ordering::Relaxed)
    }

    /// Descriptions read again whose source filters named more than
    /// [`MAX_SOURCES`] sources: not followed, the sources in use kept.
    pub fn refused_source_lists(&self) -> u64 {
        self.refused_sources.load(Ordering::Relaxed)
            + self.refused_described.load(Ordering::Relaxed)
    }

    /// Why the group was not joined for the sources the description names
    /// ([`ReceiveSession::start_filtered`]), if the system refused it: the
    /// stream is then joined for any source, and only the check on
    /// arrival keeps other sources out. A host should show it once. The
    /// stream is received either way. Updated when the sources are
    /// followed to new ones; none for a session without a source filter.
    pub fn source_warning(&self) -> Option<String> {
        recover(&self.source_warning).clone()
    }

    /// When the newest packet taken arrived, by [`net::local_now_ns`]'s
    /// clock; none before the first.
    pub fn last_packet_ns(&self) -> Option<i64> {
        Some(self.last_packet.load(Ordering::Relaxed)).filter(|ns| *ns != NO_PACKET)
    }

    /// Stops receiving. Done on drop as well.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ReceiveSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_clock_is_chosen_when_ptp_cannot_be_trusted() {
        let why = |forced, names_ptp, locked, jitter_ns| match choose_timing(
            forced, names_ptp, locked, jitter_ns,
        ) {
            Timing::Ptp => None,
            Timing::Stream { why } => Some(why),
        };
        assert_eq!(why(false, true, true, 60_000.0), None);
        assert_eq!(why(false, true, true, 1_000_000.0), None);
        assert_eq!(
            why(false, true, true, 1_000_001.0),
            Some(Why::NoisyLock {
                jitter_ns: 1_000_001.0
            })
        );
        assert_eq!(why(false, true, false, 0.0), Some(Why::NoLock));
        assert_eq!(why(false, false, false, 0.0), Some(Why::NoPtpNamed));
        // Asked for, it wins over a good lock.
        assert_eq!(why(true, true, true, 60_000.0), Some(Why::Asked));
    }

    fn ptp_in(domain: u8) -> RefClock {
        RefClock::Ptp {
            grandmaster: crate::proto::ptp::ClockIdentity([0xaa, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            domain,
        }
    }

    /// A stream whose media clock is the sender's own keeps the PTP service
    /// in its domain, to be timed by should its description change; in
    /// another domain it keeps none, so no description read again can time
    /// it by the wrong domain's clock. On loopback.
    #[test]
    fn a_sender_clocked_stream_in_another_domain_keeps_no_ptp_service() {
        for (n, (domain, kept)) in [(0, true), (3, false)].into_iter().enumerate() {
            let mut stream = wide_stream(2);
            stream.destination = Ipv4Addr::new(239, 69, 250, 50 + n as u8);
            stream.ref_clock = ptp_in(domain);
            let ptp = Arc::new(PtpService::unstarted(0));
            let session = match ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::LOCALHOST, &stream),
                ReceiveClock::Ptp(Some(ptp.clone())),
                ReceiveOptions::default(),
                StreamDescription::of(&stream).media_clock(MediaClockKind::Sender),
            ) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("no multicast here ({error}): skipped");
                    return;
                }
            };
            assert_eq!(
                *session.timing(),
                Timing::Stream {
                    why: Why::SenderMediaClock
                },
                "domain {domain}"
            );
            assert_eq!(Arc::strong_count(&ptp) > 1, kept, "domain {domain}");
        }
    }

    /// A description read again that names another PTP domain is refused
    /// (the session ends): a stream started in the service's domain is
    /// never moved to another one mid-session.
    #[test]
    fn a_description_read_again_in_another_domain_is_refused() {
        let mut old = wide_stream(2);
        old.ref_clock = ptp_in(0);
        let mut new = old.clone();
        new.ref_clock = ptp_in(3);
        let refused = crate::anchor::compare(&old, &new).expect_err("another domain");
        assert!(refused.reason().contains("PTP domain 0 → 3"), "{refused:?}");
        // The same domain, another grandmaster: taken, and said.
        new.ref_clock = RefClock::Ptp {
            grandmaster: crate::proto::ptp::ClockIdentity([0xbb, 0, 0, 0xff, 0xfe, 0, 0, 2]),
            domain: 0,
        };
        let taken = crate::anchor::compare(&old, &new).expect("the same domain");
        assert!(taken.grandmaster.is_some());
    }

    /// The library's own decision at the start, on loopback, with a PTP
    /// service in domain 0 that never locks: a stream naming its domain
    /// (or traceable time, not yet checked) waits as with no lock; one
    /// naming another domain is timed from its packets. Without a service
    /// any PTP named is one there is no lock on, as before.
    #[test]
    fn a_stream_naming_another_ptp_domain_is_timed_from_its_packets() {
        let service = || Some(Arc::new(PtpService::unstarted(0)));
        let cases = [
            (ptp_in(0), service(), Why::NoLock),
            (ptp_in(3), service(), Why::NoPtpNamed),
            (RefClock::PtpTraceable, service(), Why::NoLock),
            (ptp_in(3), None, Why::NoLock),
            (RefClock::Local, service(), Why::NoPtpNamed),
        ];
        for (n, (ref_clock, ptp, why)) in cases.into_iter().enumerate() {
            let mut stream = wide_stream(2);
            stream.destination = Ipv4Addr::new(239, 69, 250, 40 + n as u8);
            stream.ref_clock = ref_clock.clone();
            let session = match ReceiveSession::start(
                Ipv4Addr::LOCALHOST,
                &stream,
                ptp,
                ReceiveOptions::default(),
            ) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("no multicast here ({error}): skipped");
                    return;
                }
            };
            assert_eq!(
                *session.timing(),
                Timing::Stream { why },
                "a stream naming {ref_clock:?}"
            );
        }
    }

    /// A stream that names more channels than any receiver here is built for.
    fn wide_stream(channels: u16) -> StreamInfo {
        StreamInfo {
            name: "wide".to_string(),
            origin: Ipv4Addr::new(192, 0, 2, 10),
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 250, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: crate::proto::pcm::Encoding::L24,
            sample_rate: 48_000,
            channels,
            frames_per_packet: 48,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        }
    }

    #[test]
    fn a_stream_over_the_sdp_limits_is_refused_before_anything_is_set_aside() {
        // A StreamInfo made by hand, not read from a description, is held
        // to the same limits: the rate, and the bytes its ring would take.
        for (rate, channels) in [(384_001, 2), (384_000, 64), (192_000, 256)] {
            let mut stream = wide_stream(channels);
            stream.sample_rate = rate;
            let refused = ReceiveSession::start(
                Ipv4Addr::LOCALHOST,
                &stream,
                None,
                ReceiveOptions::default(),
            );
            let error = refused.err().expect("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            assert!(error.to_string().contains("over the limit"), "{error}");
        }
    }

    #[test]
    fn a_stream_with_too_many_channels_is_refused_before_anything_is_set_aside() {
        // 65535 channels would set aside gigabytes for the ring: refused before that.
        assert_eq!(MAX_CHANNELS, 256);
        for channels in [257, 65_535] {
            let refused = ReceiveSession::start(
                Ipv4Addr::LOCALHOST,
                &wide_stream(channels),
                None,
                ReceiveOptions::default(),
            );
            let error = refused.err().expect("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            assert!(error.to_string().contains("channels"), "{error}");
        }
    }

    #[test]
    fn the_counts_are_read_without_the_receivers_lock() {
        // Joins a group, on the loopback interface and not on a real one.
        let interface = Ipv4Addr::LOCALHOST;
        let mut stream = wide_stream(2);
        stream.destination = Ipv4Addr::new(239, 69, 250, 11);
        let session =
            match ReceiveSession::start(interface, &stream, None, ReceiveOptions::default()) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("no multicast here ({error}): skipped");
                    return;
                }
            };
        // Hold the lock the receiving thread takes for each packet, and
        // read the counts from another thread meanwhile.
        let held = recover(&session.receiver);
        let reader = session.counts_reader();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(reader.read()).unwrap());
        let counts = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the counts waited for the receiver's lock");
        assert_eq!(counts.packets, 0);
        drop(held);
        assert_eq!(session.counts(), counts);
    }

    /// An RTP packet of 48 frames of L24 silence at 2 channels.
    #[cfg(feature = "test-hooks")]
    fn packet(ssrc: u32, sequence: u16) -> Vec<u8> {
        let mut packet = vec![0x80, 97];
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&(u32::from(sequence) * 48).to_be_bytes());
        packet.extend_from_slice(&ssrc.to_be_bytes());
        packet.resize(12 + 48 * 2 * 3, 0);
        packet
    }

    /// Sends on loopback from two addresses: run with the loopback PTP
    /// tests (CI's step for them), as the other tests that send there.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_session_started_from_one_source_ignores_every_other_and_counts_them() {
        // Loopback only: two senders on one group, from 127.0.0.1 and
        // 127.0.0.2, each with the loopback interface as its way out.
        let interface = Ipv4Addr::LOCALHOST;
        let mut stream = wide_stream(2);
        stream.destination = Ipv4Addr::new(239, 69, 250, 12);
        let session = match ReceiveSession::start_from(
            interface,
            &stream,
            None,
            ReceiveOptions::default(),
            Ipv4Addr::LOCALHOST,
        ) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("no multicast here ({error}): skipped");
                return;
            }
        };
        let sender = |from: Ipv4Addr| -> Option<std::net::UdpSocket> {
            let socket = std::net::UdpSocket::bind((from, 0)).ok()?;
            let options = socket2::SockRef::from(&socket);
            options.set_multicast_if_v4(&interface).ok()?;
            // A time to live of 0: it cannot leave this machine.
            options.set_multicast_ttl_v4(0).ok()?;
            Some(socket)
        };
        let (Some(ours), Some(foreign)) = (
            sender(Ipv4Addr::LOCALHOST),
            sender(Ipv4Addr::new(127, 0, 0, 2)),
        ) else {
            eprintln!("no second loopback address here: skipped");
            return;
        };
        let to = (stream.destination, stream.port);
        for sequence in 0..20u16 {
            ours.send_to(&packet(1, sequence), to).unwrap();
            foreign.send_to(&packet(2, sequence), to).unwrap();
            foreign.send_to(&packet(1, sequence + 100), to).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.counts().packets < 20 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        let counts = session.counts();
        assert_eq!(counts.packets, 20, "{counts:?}");
        assert_eq!(counts.other_senders, 0, "{counts:?}");
        assert_eq!(counts.duplicates, 0, "{counts:?}");
        assert_eq!(session.foreign_packets(), 40);
        // A session started without a source counts none.
        let open =
            ReceiveSession::start(interface, &stream, None, ReceiveOptions::default()).unwrap();
        assert_eq!(open.foreign_packets(), 0);
    }

    /// Sends on loopback from two addresses, as the test above.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_session_joined_for_its_source_is_given_no_other_by_the_system_and_drops_any_that_comes() {
        let interface = Ipv4Addr::LOCALHOST;
        let mut stream = wide_stream(2);
        stream.destination = Ipv4Addr::new(239, 69, 250, 13);
        let start = |sources: &[Ipv4Addr]| {
            ReceiveSession::start_filtered(
                interface,
                &stream,
                None,
                ReceiveOptions::default(),
                DescriptionSource::Fixed,
                sources,
            )
        };
        let session = match start(&[Ipv4Addr::LOCALHOST]) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("no multicast here ({error}): skipped");
                return;
            }
        };
        let sender = |from: Ipv4Addr| -> Option<std::net::UdpSocket> {
            let socket = std::net::UdpSocket::bind((from, 0)).ok()?;
            let options = socket2::SockRef::from(&socket);
            options.set_multicast_if_v4(&interface).ok()?;
            options.set_multicast_ttl_v4(0).ok()?;
            Some(socket)
        };
        let (Some(ours), Some(foreign)) = (
            sender(Ipv4Addr::LOCALHOST),
            sender(Ipv4Addr::new(127, 0, 0, 2)),
        ) else {
            eprintln!("no second loopback address here: skipped");
            return;
        };
        let to = (stream.destination, stream.port);
        for sequence in 0..20u16 {
            ours.send_to(&packet(1, sequence), to).unwrap();
            foreign.send_to(&packet(2, sequence), to).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.counts().packets < 20 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        let counts = session.counts();
        // Whichever did it, the other source is not in the stream.
        assert_eq!(counts.packets, 20, "{counts:?}");
        assert_eq!(counts.other_senders, 0, "{counts:?}");
        if session.source_warning().is_none() && cfg!(target_os = "linux") {
            // Joined for the source: the system gave the socket none of
            // the other's packets, so the check after arrival met none.
            assert_eq!(session.foreign_packets(), 0);
        } else {
            // Joined for any source: the check after arrival did it.
            assert_eq!(session.foreign_packets(), 20);
        }
        drop(session);
        // More sources than are joined one by one: joined for any source,
        // said, and the check after arrival drops the rest.
        let many: Vec<Ipv4Addr> = (1..=net::MAX_SSM_SOURCES as u8 + 1)
            .map(|n| Ipv4Addr::new(127, 0, 0, n))
            .collect();
        let wide = start(&many).unwrap();
        let warning = wide.source_warning().expect("a warning");
        assert!(warning.contains("any source"), "{warning}");
        // A stream without a source filter says nothing and checks nothing.
        let plain = start(&[]).unwrap();
        assert_eq!(plain.source_warning(), None);
        assert_eq!(plain.foreign_packets(), 0);
    }

    #[test]
    fn a_list_of_sources_never_vouches_for_itself_and_the_real_sender_is_followed() {
        use std::net::UdpSocket;
        let group = Ipv4Addr::new(239, 69, 250, 14);
        let real = Ipv4Addr::LOCALHOST;
        let moved = Ipv4Addr::new(127, 0, 0, 2);
        let third = Ipv4Addr::new(127, 0, 0, 3);
        let (socket, how) =
            net::open_receiver_from(group, 0, Ipv4Addr::LOCALHOST, false, &[real]).unwrap();
        if !how.source_specific {
            eprintln!("no source-specific join here ({:?}): skipped", how.warning);
            return;
        }
        let port = socket.local_addr().unwrap().port();
        let send_from = |from: Ipv4Addr| -> Option<UdpSocket> {
            let sender = UdpSocket::bind((from, 0)).ok()?;
            let options = socket2::SockRef::from(&sender);
            options.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).ok()?;
            options.set_multicast_ttl_v4(0).ok()?;
            Some(sender)
        };
        let (Some(from_real), Some(from_moved)) = (send_from(real), send_from(moved)) else {
            eprintln!("no second loopback address here: skipped");
            return;
        };
        let heard_from = |n: u8| {
            from_real.send_to(&[n], (group, port)).unwrap();
            from_moved.send_to(&[n], (group, port)).unwrap();
            let mut buf = [0u8; 8];
            let mut from = Vec::new();
            while let Ok((_, address)) = socket.recv_from(&mut buf) {
                from.push(address.ip());
            }
            from
        };
        if !heard_from(1).contains(&IpAddr::V4(real)) {
            eprintln!("no multicast on loopback here: skipped");
            return;
        }
        let mut membership = Membership::joined_from(group, Ipv4Addr::LOCALHOST, &[real], &how);
        let mut allowed = vec![real];
        let warning = Mutex::new(None);
        let events = Mutex::new(EventLog::default());
        let refused = AtomicU64::new(0);
        let mut anchoring = Reanchoring::new(&wide_stream(2), SourceKind::Sap, 48);
        let mut told = Vec::new();
        let mut follow = |anchoring: &Reanchoring,
                          allowed: &mut Vec<Ipv4Addr>,
                          from: Option<IpAddr>,
                          sources: Vec<Ipv4Addr>| {
            follow_sources(
                Some(anchoring),
                &mut membership,
                &socket,
                allowed,
                &warning,
                &events,
                &refused,
                from,
                sources,
            )
        };
        // Before the first packet nothing is accepted, not even from the
        // sender's own address.
        assert!(!follow(
            &anchoring,
            &mut allowed,
            Some(IpAddr::V4(real)),
            vec![moved]
        ));
        // The stream's packets arrive from `real`.
        anchoring.packet(1, None, 0, Some(IpAddr::V4(real)), &mut told);
        // A third host announces a description naming itself: nothing
        // changes, and the real sender is still the one received.
        assert!(!follow(
            &anchoring,
            &mut allowed,
            Some(IpAddr::V4(third)),
            vec![third]
        ));
        // Nor does one from the address it names as the new source.
        assert!(!follow(
            &anchoring,
            &mut allowed,
            Some(IpAddr::V4(moved)),
            vec![moved]
        ));
        assert_eq!(allowed, [real]);
        assert!(recover(&events).events.is_empty(), "no SourcesFollowed");
        if cfg!(target_os = "linux") {
            assert_eq!(heard_from(2), [IpAddr::V4(real)], "no rejoin was made");
        }
        // The same list from the real sender's address is followed.
        assert!(follow(
            &anchoring,
            &mut allowed,
            Some(IpAddr::V4(real)),
            vec![moved]
        ));
        assert_eq!(allowed, [moved]);
        assert_eq!(
            recover(&events).events.back(),
            Some(&ReceiveEvent::SourcesFollowed {
                sources: vec![moved]
            })
        );
        if cfg!(target_os = "linux") {
            assert_eq!(heard_from(3), [IpAddr::V4(moved)]);
        }
        // The same sources in another order are not a change.
        assert!(follow(&anchoring, &mut allowed, None, vec![real, moved]));
        assert!(!follow(&anchoring, &mut allowed, None, vec![moved, real]));
        assert_eq!(
            recover(&events).events.len(),
            2,
            "one event for each change"
        );
        // A list longer than a session keeps: refused, counted, the
        // sources in use kept.
        let many: Vec<_> = (0..=MAX_SOURCES as u32).map(Ipv4Addr::from).collect();
        assert!(!follow(&anchoring, &mut allowed, None, many));
        assert_eq!(refused.load(Ordering::Relaxed), 1);
        assert_eq!(allowed, [real, moved]);
    }

    #[test]
    fn a_source_list_is_kept_sorted_once_each_and_bounded() {
        let (a, b) = (Ipv4Addr::new(192, 0, 2, 9), Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(source_list(vec![a, b, a]), Some(vec![b, a]));
        let most: Vec<_> = (0..MAX_SOURCES as u32).map(Ipv4Addr::from).collect();
        assert_eq!(
            source_list(most.clone()).map(|l| l.len()),
            Some(MAX_SOURCES)
        );
        let mut more = most;
        more.push(a);
        assert_eq!(source_list(more), None);
    }

    #[test]
    fn a_description_naming_too_many_sources_is_refused_before_they_are_gathered() {
        let mut stream = wide_stream(2);
        stream.source = Some(Ipv4Addr::new(198, 51, 100, 7));
        let many: Vec<String> = (0..=MAX_SOURCES as u32)
            .map(|n| Ipv4Addr::from(0xC633_6400 + n).to_string())
            .collect();
        let text = stream
            .to_sdp()
            .replace("198.51.100.7\r\n", &format!("{}\r\n", many.join(" ")));
        let sdp = paradiso_proto::sdp::Sdp::parse(&text).unwrap();
        assert_eq!(source_filter_addresses(&sdp), MAX_SOURCES + 1);
        let described = StreamDescription::from_sdp(&sdp, &stream);
        assert!(described.sources.is_empty());
        let refused = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &stream),
            ReceiveClock::Ptp(None),
            ReceiveOptions::default(),
            described,
        );
        let error = refused.err().expect("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("65 sources"), "{error}");
    }

    #[test]
    fn the_receiving_thread_says_whether_it_got_real_time_scheduling() {
        let stream = wide_stream(2);
        let Ok(session) = ReceiveSession::start(
            Ipv4Addr::LOCALHOST,
            &stream,
            None,
            ReceiveOptions::default(),
        ) else {
            eprintln!("no multicast here: skipped");
            return;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.realtime().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Given or refused, depending on this machine's limits: said.
        assert!(session.realtime().is_some());
    }

    #[test]
    fn why_reads_without_the_tools_words() {
        assert_eq!(Why::Asked.to_string(), "asked for");
        assert_eq!(Why::NoPtpNamed.to_string(), "the stream names no PTP clock");
        assert_eq!(Why::NoLock.to_string(), "no PTP lock");
        assert_eq!(
            Why::NoisyLock {
                jitter_ns: 1_000_001.0
            }
            .to_string(),
            "the PTP lock is too noisy (jitter 1.0 ms)"
        );
    }

    #[test]
    fn recording_carries_on_after_the_stream_starts_again_elsewhere() {
        let mut reading = ReadCursor::default();
        // Nothing from before the stream's first packet.
        assert_eq!(reading.advance(Some(1480), Some(1000), 48_000), None);
        assert_eq!(reading.advance(Some(2000), Some(1480), 48_000), None);
        assert_eq!(
            reading.advance(Some(2480), Some(1960), 48_000),
            Some((1480, 480))
        );
        // The sender starts again with timestamps half the range away.
        let base = 1960u32.wrapping_sub(1 << 31).wrapping_add(7);
        assert_eq!(reading.advance(Some(base + 480), Some(base), 48_000), None);
        assert_eq!(
            reading.advance(Some(base + 960), Some(base + 480), 48_000),
            Some((base, 480))
        );
        // The same while still waiting for the first audio.
        let mut reading = ReadCursor::default();
        assert_eq!(reading.advance(Some(1480), Some(1000), 48_000), None);
        assert_eq!(reading.advance(Some(base + 480), Some(base), 48_000), None);
        assert_eq!(
            reading.advance(Some(base + 960), Some(base + 480), 48_000),
            Some((base, 480))
        );
    }
}
