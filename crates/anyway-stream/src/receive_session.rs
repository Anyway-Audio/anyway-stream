// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Receives one stream: joins it, chooses what it is timed by, and keeps
//! its audio and its clock ready for whoever plays or records it.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::am824::StatusReader;
use crate::anchor::{
    Action, AnchorWriter, MediaAnchor, Reanchoring, ReceiveEvent, RestartKind, Retime, SourceKind,
};
use crate::clock::{ClockModel, ClockSource, MediaClock};
use crate::keepalive::reporter::{Reporter, Tally};
use crate::leg_senders::LegSenders;
use crate::leg_times::LegTimes;
use crate::leg_watch::LegWatch;
use crate::link::{Holders, LinkChange, Membership};
use crate::media_clock::MediaClockKind;
use crate::merge::{Disagreement, MergeConfig, Merger, Offer, LEG_COUNT_WORDS, MAX_LEGS};
pub use crate::merge::{LegCounts, LegCountsReader, LegState, ReceiverClass};
use crate::net;
use crate::proto::sdp::{RefClock, StreamInfo};
use crate::ptp_service::PtpService;
use crate::receiver::{CountsReader, ReceiveCounts, Receiver, ReceiverConfig, ReceiverStats};
use crate::redescribe::{DescriptionSource, DescriptionWatch, LegSection, Trust, Unreadable};
use crate::relay::{Tap, TapError, RELAY_RATE};
use crate::ring::{ChannelSet, RingChannels, RingReader, Snapshot};
use crate::sleep;
use crate::stream_clock::{Heard, SharedStreamClock, StreamClock};
use crate::sync_watch::{PtpState, SyncWatch, NOISY_LOCK_NS};
pub use crate::transit_seen::TransitSeen;
use crate::transit_seen::{Seen, SeenReader};

/// What a link offset leaves for the audio's trip across the network, on
/// top of whatever the sound card itself needs: for a stream on two or more
/// legs, and for a recording. What is played from one leg is allowed less,
/// [`play_allowance_ms`].
pub const NETWORK_ALLOWANCE_MS: f64 = 10.0;
/// What the trip itself is allowed for a stream played from one leg, beside
/// the packet's own length. In an hour on a wired network the latest packets
/// of three senders took 0.2, 3.0 and 3.1 ms beside their length: a hardware
/// unit's, an idle Mac's and a Linux laptop's with every processor busy.
const PLAY_TRIP_MS: f64 = 5.0;

/// What a player should allow the network for a stream on one leg timed by
/// PTP, on top of the sound card's delay: 5 ms and the packet's own length,
/// which is on its way only once it is whole. 6 ms for packets of 1 ms.
///
/// The same for every receiver, and not what each has seen: two speakers on
/// two computers would else be out of step. Late audio raises it
/// ([`crate::playout::LinkOffset::automatic`]).
pub fn play_allowance_ms(packet_frames: u32, sample_rate: u32) -> f64 {
    PLAY_TRIP_MS + f64::from(packet_frames) * 1e3 / f64::from(sample_rate.max(1))
}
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
#[non_exhaustive]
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
    /// Timed by PTP until its sender's clock was seen to run at another
    /// rate than this network's PTP time: a synchronisation failure (see
    /// [`crate::sync_watch`] and [`ReceiveEvent::SyncFailure`]).
    SyncFailure {
        /// The sender's clock against PTP, in parts per million: positive
        /// when it runs fast.
        ppm: f64,
    },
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
            Why::SyncFailure { ppm } => write!(
                f,
                "its clock drifted {ppm:+.1} ppm from this network's PTP: sync failure"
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
const RETIMED_SYNC: u8 = 4;

/// Whether a stream that began timed by PTP or not (`began`) is timed by it
/// now, from [`ReceiveSession::timing_now`]'s word.
pub(crate) fn timed_by_ptp(began: bool, now: u8) -> bool {
    match now {
        RETIMED_NOT => began,
        now => now == RETIMED_PTP,
    }
}

/// What a received stream is timed by.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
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
#[non_exhaustive]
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
/// thread before it reads on without timing the packet: 64, some 20 µs on a
/// machine with time to spare, where a record takes a few atomic
/// operations. On a busy one a yield may cost a time slice of another
/// thread's (64 took 360 ms on two processors shared with four busy
/// loops), so it gives up after
/// [`RECORDING_WAIT`] too, and does not wait again for a record it has
/// waited for in vain.
const RECORDING_WAITS: u32 = 64;
/// See [`RECORDING_WAITS`].
const RECORDING_WAIT: Duration = Duration::from_millis(1);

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
    } else if jitter_ns > NOISY_LOCK_NS {
        Why::NoisyLock { jitter_ns }
    } else {
        return Timing::Ptp;
    };
    Timing::Stream { why }
}

/// The clocks a receiving thread keeps of a stream's own: the one played
/// by when it is timed from its packets, and the one that follows it
/// beside PTP otherwise. One of the two always holds a clock.
struct Clocks {
    recovering: Option<StreamClock>,
    spare: Option<StreamClock>,
}

impl Clocks {
    /// How far behind its line the stream's own clock, played by or not,
    /// has a packet stamped `timestamp` that came at `arrival_ns`.
    fn lag_ns(&self, arrival_ns: i64, timestamp: u32, sample_rate: u32) -> i64 {
        let clock = self.recovering.as_ref().or(self.spare.as_ref());
        let media = MediaClock {
            sample_rate,
            offset: 0,
        };
        let due = clock
            .and_then(StreamClock::model)
            .map_or(timestamp, |line| {
                media.timestamp_at(line.ptp_ns(arrival_ns))
            });
        let frames = i64::from(due.wrapping_sub(timestamp) as i32);
        frames * 1_000_000_000 / i64::from(sample_rate.max(1))
    }

    /// A packet of the stream for whichever clock is kept. Whether the one
    /// played by changed.
    fn heard(&mut self, arrival_ns: i64, timestamp: u32, heard: Heard) -> bool {
        // Timed by PTP, the stream's own clock is kept following it all the
        // same, not published: should a sync failure retime it, it is
        // settled already.
        if let Some(spare) = &mut self.spare {
            spare.packet_heard(arrival_ns, timestamp, heard);
        }
        self.recovering
            .as_mut()
            .is_some_and(|clock| clock.packet_heard(arrival_ns, timestamp, heard))
    }

    /// The stream is retimed: from its packets' arrival (`arrival`), with
    /// the clock that followed it as it is (`kept`, the sender's clock
    /// being the same) or started again; or by PTP, the clock kept
    /// following beside it.
    fn retime(&mut self, arrival: bool, kept: bool, rate: u32, hold_delay: bool) {
        if !arrival {
            if let Some(clock) = self.recovering.take() {
                self.spare = Some(clock);
            }
            return;
        }
        if self.recovering.is_none() {
            self.recovering = self.spare.take();
        }
        match &mut self.recovering {
            Some(clock) if !kept => clock.reset(),
            Some(_) => {}
            None => self.recovering = Some(StreamClock::new(rate, hold_delay)),
        }
    }
}

/// A packet's transit by PTP, in nanoseconds: its arrival, `ptp_now`,
/// less the PTP time its `timestamp` stands for at `media`'s offset.
fn transit_ns(media: &MediaClock, ptp_now: i64, timestamp: u32) -> i64 {
    let frame = media.frame(ptp_now);
    let behind = media.timestamp(frame).wrapping_sub(timestamp) as i32 as i64;
    ptp_now - media.ptp_ns(frame - behind)
}

/// The PTP clock's state for the sync watch, read without waiting: from
/// the service's snapshot when there is one (the `last` state when it is
/// being written; none before one was read), else a host's clock, locked
/// when it has a time.
fn sync_state(ptp: Option<&PtpService>, locked: bool, last: Option<PtpState>) -> Option<PtpState> {
    let Some(ptp) = ptp else {
        return Some(PtpState::host(locked));
    };
    match ptp.try_status_snapshot() {
        Some(snapshot) => Some(PtpState {
            generation: snapshot.generation,
            locked: locked && snapshot.locked,
            jitter_ns: ptp.jitter_ns_now(),
            grandmaster: snapshot.grandmaster.map(|id| u64::from_be_bytes(id.0)),
            locked_since_ns: ptp.locked_since_ns(),
        }),
        None => last.map(|last| PtpState { locked, ..last }),
    }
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
    /// allows ([`anyway_stream_proto::sdp::Sdp::include_sources`]); given once.
    /// Source filters naming more than [`MAX_SOURCES`] addresses are not
    /// read (that costs the square of their number), and
    /// [`ReceiveSession::start_with`] refuses the description.
    pub fn from_sdp(sdp: &anyway_stream_proto::sdp::Sdp, stream: &StreamInfo) -> StreamDescription {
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
    /// See [`ReceiveTarget::by_its_interface_only`].
    held: bool,
}

impl ReceiveTarget {
    /// The stream is taken only as it comes in on its interface, in a
    /// computer that has another in another network: also one sent to the
    /// interface's own address, which a device in the other network can
    /// send to through that one's interface. Such a packet is left out and
    /// counted in [`ReceiveSession::foreign_packets`]. (A multicast stream is
    /// always taken so: see [`net::open_receiver`].) What this computer sends
    /// itself is taken.
    ///
    /// Where several interfaces hold the address, it is taken by any of them.
    ///
    /// Starting is refused with no interface named (0.0.0.0) and for a
    /// unicast stream not sent to the interface's address (both
    /// InvalidInput), and where the system does not say on which
    /// interface a packet came in (Unsupported: Windows for now).
    pub fn by_its_interface_only(mut self) -> ReceiveTarget {
        self.held = true;
        self
    }

    /// `stream`, received on `interface`.
    pub fn one(interface: Ipv4Addr, stream: &StreamInfo) -> ReceiveTarget {
        ReceiveTarget {
            interface,
            stream: stream.clone(),
            held: false,
        }
    }
}

/// How a stream is to be received.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct ReceiveOptions {
    /// Time the stream from its own packets whatever clock it names.
    pub stream_clock: bool,
    /// Follow changes in the network's delay ten times more slowly, when
    /// the stream is timed from its own packets.
    pub hold_delay: bool,
    /// How far behind the clock a recording reads the stream, in frames.
    /// By default 10 ms, or 250 ms when timed from the stream's packets.
    pub read_behind_frames: Option<u32>,
    /// What is done when a stream timed by PTP is seen to have a sender
    /// whose clock is not this network's PTP time (see
    /// [`crate::sync_watch`]): by default it is retimed from its own
    /// packets.
    pub on_sync_failure: OnSyncFailure,
    /// The channels that are kept, all unless set: memory is taken for
    /// these only, and the others read as silence. See
    /// [`ReceiveSession::use_channels`].
    pub used: ChannelSet,
    /// Send the sender of a unicast stream no RTCP reports. By default a
    /// short one goes to it about every 5 s, so that it knows its receiver
    /// is there (AES67-2023 clause 6.3; see [`crate::keepalive`]): from the
    /// port after the stream's, to where the sender's own reports come
    /// from, or to the port after the stream's at its address. A multicast
    /// stream's sender is never sent any.
    pub no_reports: bool,
    /// Keep every sample of a 32-bit float stream with the bits it came
    /// with, for a recording: see [`Receiver::keep_float_bits`]. What is
    /// read may then be NaN or infinite: not for playing.
    pub keep_float_bits: bool,
}

/// What a session does on a synchronisation failure
/// ([`ReceiveEvent::SyncFailure`]), for [`ReceiveOptions::on_sync_failure`].
/// Either way it is said, and counted ([`ReceiveSession::sync_failures`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnSyncFailure {
    /// Time the stream from its own packets from then on
    /// ([`Why::SyncFailure`]), with the stream clock that has been
    /// following it all along: one discontinuity, and no wait for a clock
    /// to settle. It is timed by PTP again only on a changed description or
    /// by [`ReceiveSession::return_to_ptp`], never because the clocks seem
    /// to agree again.
    #[default]
    Retime,
    /// Only say it: the stream stays timed by PTP. For a player that must
    /// not change how it is timed (the virtual sound card, where timing
    /// from packets is silence until it resamples each feed).
    Report,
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

    fn stream_timed(&self) -> Option<bool> {
        Some(self.ptp.is_none() || self.arrival.load(Ordering::Acquire))
    }

    fn began_ns(&self) -> Option<i64> {
        self.in_use().began_ns()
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
/// [`anyway_stream_proto::sdp::Sdp::include_sources`] would gather, counted in
/// one pass, so that a list too long is refused before it is gathered.
pub(crate) fn source_filter_addresses(sdp: &anyway_stream_proto::sdp::Sdp) -> usize {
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

/// The media section of `sdp` that a leg of a stream sent twice or more
/// (ST 2022-7) is described by: the one whose `a=mid` is `mid`, when the
/// leg has one; else the only section sent to `group`, if just one is.
/// Two sections to one group, told apart only by their sources (RFC 7104
/// section 4.1), need the mid.
pub(crate) fn leg_section<'a>(
    sdp: &'a anyway_stream_proto::sdp::Sdp,
    mid: Option<&str>,
    group: Ipv4Addr,
) -> Option<&'a anyway_stream_proto::sdp::Media> {
    if let Some(mid) = mid {
        return sdp.media.iter().find(|m| m.mid() == Some(mid));
    }
    let mut to_group = sdp
        .media
        .iter()
        .filter(|m| m.connection.or(sdp.connection).map(|c| c.address) == Some(group));
    match (to_group.next(), to_group.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// The sources the include-mode source filter of one media section of
/// `sdp`, `media`, allows for `group`: that section's own `source-filter`
/// lines, else the session's, as
/// [`anyway_stream_proto::sdp::Sdp::include_sources`] reads them for a
/// description of that section alone. The other sections' lines are not
/// read: in a description of a stream sent twice to one group from two
/// sources, each section names its own (RFC 7104 section 4.1).
pub(crate) fn section_sources(
    sdp: &anyway_stream_proto::sdp::Sdp,
    media: &anyway_stream_proto::sdp::Media,
    group: Ipv4Addr,
) -> Option<Vec<Ipv4Addr>> {
    let mut alone = sdp.clone();
    alone.media = vec![media.clone()];
    alone.include_sources(group)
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
        if reanchoring.is_none_or(|r| r.vouched(from).is_err()) {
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

/// One path a stream comes in on, as the receiving thread opens it: the
/// interface, the address and port the stream is sent to there, and the
/// sources taken from it.
#[derive(Debug, Clone)]
struct LegPlan {
    interface: Ipv4Addr,
    destination: Ipv4Addr,
    port: u16,
    check: SourceCheck,
    /// Taken only as it comes in on the interface
    /// ([`ReceiveTarget::by_its_interface_only`]).
    held: bool,
    /// One leg of two or more (see [`LegPlan::of_redundant`]).
    redundant: Option<RedundantLeg>,
}

/// How a leg of a stream received on two or more is told from the others.
#[derive(Debug, Clone)]
struct RedundantLeg {
    /// The `a=mid` of its media section, if it was read from one.
    mid: Option<String>,
    /// Whether another leg is sent to the same port (on any address).
    port_shared: bool,
}

impl LegPlan {
    /// `stream`, received on `interface` from the sources `check` allows.
    fn of(interface: Ipv4Addr, stream: &StreamInfo, check: SourceCheck) -> LegPlan {
        LegPlan {
            interface,
            destination: stream.destination,
            port: stream.port,
            check,
            held: false,
            redundant: None,
        }
    }

    /// The same, as one leg of two or more: its socket takes only what
    /// is sent to its own address (see [`LegSocket::open`]).
    fn of_redundant(
        interface: Ipv4Addr,
        stream: &StreamInfo,
        check: SourceCheck,
        leg: RedundantLeg,
    ) -> LegPlan {
        LegPlan {
            redundant: Some(leg),
            ..LegPlan::of(interface, stream, check)
        }
    }
}

/// One path a stream sent twice or more comes in on (a "leg", as SMPTE ST
/// 2022-7 calls it), for [`ReceiveSession::start_redundant`]: the
/// interface it comes in on, the stream as described for that path (its
/// address and port; the rest must agree with the other legs), and the
/// sources taken from it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leg {
    /// The interface the leg comes in on.
    pub interface: Ipv4Addr,
    /// The stream as described for this leg.
    pub stream: StreamInfo,
    /// The sources the leg's packets are taken from (none: any). Set
    /// through [`Leg::sources`] (which also joins the group for them) or
    /// [`Leg::only_from`] (which joins for any source): set here directly,
    /// the group is joined as the leg was made, for any source after
    /// [`Leg::new`].
    pub sources: Vec<Ipv4Addr>,
    /// Whether the group is joined for those sources.
    join: bool,
    /// The `a=mid` of the media section the leg was read from, by which
    /// its sources are read again from a description read again.
    mid: Option<String>,
}

impl Leg {
    /// `stream`, received on `interface` from any source.
    pub fn new(interface: Ipv4Addr, stream: &StreamInfo) -> Leg {
        Leg {
            interface,
            stream: stream.clone(),
            sources: Vec::new(),
            join: false,
            mid: None,
        }
    }

    /// The leg described by `sdp` for `stream` (one of its media sections,
    /// as [`anyway_stream_proto::sdp::Sdp::duplicates`] gives them), received
    /// on `interface`: with the sources that section's own include-mode
    /// source filter allows for its group (else the session's), joined
    /// for as [`Leg::sources`] says. Each leg's are its section's only, so
    /// that two legs sent to one group from two sources (RFC 7104 section
    /// 4.1) are told apart. The section's `a=mid` is kept, to read the
    /// leg's sources from the same section when the description is read
    /// again.
    pub fn from_sdp(
        interface: Ipv4Addr,
        sdp: &anyway_stream_proto::sdp::Sdp,
        stream: &StreamInfo,
    ) -> Leg {
        let section = sdp.media_of(stream);
        let sources = match section {
            Some(media) => section_sources(sdp, media, stream.destination),
            None => sdp.include_sources(stream.destination),
        };
        let mut leg = Leg::new(interface, stream).sources(sources.unwrap_or_default());
        leg.mid = section.and_then(|m| m.mid()).map(str::to_string);
        leg
    }

    /// The same, joined for these sources only and taking packets from
    /// them only (none: any), as [`ReceiveSession::start_filtered`] does.
    pub fn sources(mut self, sources: Vec<Ipv4Addr>) -> Leg {
        self.join = !sources.is_empty();
        self.sources = sources;
        self
    }

    /// The same, taking packets only from `source` (joined for any), as
    /// [`ReceiveSession::start_from`] does.
    pub fn only_from(mut self, source: Ipv4Addr) -> Leg {
        self.sources = vec![source];
        self.join = false;
        self
    }
}

/// How a stream sent on two or more legs is received, for
/// [`ReceiveSession::start_redundant`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RedundancyOptions {
    /// The receiver class (SMPTE ST 2022-7:2019 clause 7): the largest
    /// difference between the legs' delays that is ridden through. Classes
    /// A (10 ms, the default) and B (50 ms) are taken; C is not yet.
    pub class: ReceiverClass,
}

impl RedundancyOptions {
    /// Receiving as `class` claims.
    pub fn new(class: ReceiverClass) -> RedundancyOptions {
        RedundancyOptions { class }
    }

    /// What a player should allow the network, in milliseconds, on top of
    /// the sound card's delay: [`NETWORK_ALLOWANCE_MS`] for the faster
    /// leg's trip and the class's bound on the difference between the
    /// legs, so that the slower leg's copies are in time when the faster
    /// leg fails (20 ms for Class A, 60 ms for Class B). Fixed at the
    /// start: see [`crate::playout::LinkOffset::redundant`]. It is also
    /// how far behind the clock a recording reads by default.
    pub fn network_allowance_ms(&self) -> f64 {
        NETWORK_ALLOWANCE_MS + self.class.pd_bound_ns(false) as f64 / 1e6
    }
}

/// What a session on two or more legs shares with its receiving thread.
struct Legs {
    /// Each leg's counts, published after each of its packets.
    counts: Arc<[Snapshot<LEG_COUNT_WORDS>]>,
    /// Each leg's earliest and latest transit since last asked, packed
    /// (see [`pack_transit`]).
    transit: Box<[AtomicU64]>,
    /// Each leg's state at the last look ([`LegState`] as a byte).
    states: Box<[AtomicU8]>,
    /// Whether the stream was protected at the last look.
    protected: AtomicBool,
    /// Whose packets each leg brings, for [`ReceiveSession::leg_senders`].
    senders: Box<[Snapshot<LEG_SENDER_WORDS>]>,
    /// The address asked for by [`ReceiveSession::follow_sender`] for each
    /// leg, with [`ASKED`]; 0: none.
    follow: Box<[AtomicU64]>,
    /// Whether each leg takes packets from a list of sources only, now.
    filtered: Box<[AtomicBool]>,
}

/// Words in a [`LegSender`] as published: whether an address is played and
/// which, whether one is refused and which, its SSRC and since when.
const LEG_SENDER_WORDS: usize = 4;
/// Above an IPv4 address in one word: there is one.
const ASKED: u64 = 1 << 32;

/// Whose packets come on a leg of a stream on two or more (see
/// [`ReceiveSession::leg_senders`]).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LegSender {
    /// The address the stream comes from on this leg; `None` until it has
    /// brought it for 50 packets.
    pub playing: Option<Ipv4Addr>,
    /// Another sender there, not played: the one that sends most, if there are
    /// several.
    pub refused: Option<RefusedSender>,
}

/// A sender whose packets on a leg are not played: see
/// [`ReceiveEvent::StrangerRefused`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusedSender {
    /// The address its packets come from.
    pub address: Ipv4Addr,
    /// The SSRC they carried last.
    pub ssrc: u32,
    /// When it was first heard, in the local time of
    /// [`crate::net::local_now_ns`].
    pub since_ns: i64,
}

impl LegSender {
    fn of(senders: &LegSenders, leg: usize) -> LegSender {
        LegSender {
            playing: senders.playing(leg),
            refused: senders.stranger(leg).map(|stranger| RefusedSender {
                address: stranger.from,
                ssrc: stranger.ssrc,
                since_ns: stranger.since_ns,
            }),
        }
    }

    fn words(self) -> [u64; LEG_SENDER_WORDS] {
        let word =
            |address: Option<Ipv4Addr>| address.map_or(0, |a| ASKED | u64::from(a.to_bits()));
        let refused = self.refused;
        [
            word(self.playing),
            word(refused.map(|r| r.address)),
            refused.map_or(0, |r| r.ssrc.into()),
            refused.map_or(0, |r| r.since_ns as u64),
        ]
    }

    fn from_words(words: [u64; LEG_SENDER_WORDS]) -> LegSender {
        let address = |word: u64| (word & ASKED != 0).then(|| Ipv4Addr::from_bits(word as u32));
        LegSender {
            playing: address(words[0]),
            refused: address(words[1]).map(|address| RefusedSender {
                address,
                ssrc: words[2] as u32,
                since_ns: words[3] as i64,
            }),
        }
    }
}

/// No transit since last asked: a range whose low end is above its high.
const NO_TRANSIT: u64 = pack_transit(i32::MAX, i32::MIN);

const fn pack_transit(low: i32, high: i32) -> u64 {
    (low as u32 as u64) << 32 | high as u32 as u64
}

fn unpack_transit(packed: u64) -> Option<(i32, i32)> {
    let (low, high) = ((packed >> 32) as u32 as i32, packed as u32 as i32);
    (low <= high).then_some((low, high))
}

/// Widens a leg's transit range by `transit`, from the receiving thread.
fn note_transit(range: &AtomicU64, transit: i32) {
    // A reader may take the range between the load and the store: then
    // try again on what it left.
    let mut packed = range.load(Ordering::Relaxed);
    loop {
        let (low, high) = unpack_transit(packed).unwrap_or((transit, transit));
        let wider = pack_transit(low.min(transit), high.max(transit));
        match range.compare_exchange_weak(packed, wider, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(now) => packed = now,
        }
    }
}

/// A leg's name in a sentence: A for the first, B for the second.
fn leg_name(leg: usize) -> char {
    (b'A' + leg.min(25) as u8) as char
}

fn state_byte(state: LegState) -> u8 {
    match state {
        LegState::Absent => 0,
        LegState::Active => 1,
        LegState::Silent => 2,
        LegState::Disagrees => 3,
    }
}

fn byte_state(byte: u8) -> LegState {
    match byte {
        1 => LegState::Active,
        2 => LegState::Silent,
        3 => LegState::Disagrees,
        _ => LegState::Absent,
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
    /// The address packets are taken only when sent to, when the system
    /// says where each was sent: a leg of two or more, whose socket could
    /// otherwise be handed another leg's packets.
    sent_to: Option<Ipv4Addr>,
    /// The interfaces packets are taken from, when the leg is held to those
    /// that hold its address (unicast only).
    held: Option<Holders>,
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
    ///
    /// A leg of two or more takes only what is sent to its own address:
    /// a unicast leg's socket is bound to that address, not to any, so
    /// that two legs sent to two of this machine's addresses on one port
    /// each get their own (bound to any address, the system may hand
    /// either leg's packets to either socket). One whose address is not
    /// this machine's is bound to any address, as one leg is, unless
    /// another leg uses its port: refused then, as the two could not be
    /// told apart. Where the system says the address each packet was sent
    /// to (Linux, macOS), a packet sent elsewhere (another leg's group,
    /// handed to this socket as Linux hands every group joined on the
    /// machine to a socket bound to the port) is left out too.
    fn open(leg: &LegPlan) -> io::Result<(LegSocket, Option<String>)> {
        let SourceCheck { allowed, join: ssm } = leg.check.clone();
        let joined_for: &[Ipv4Addr] = if ssm { &allowed } else { &[] };
        let own = match &leg.redundant {
            None if leg.held => {
                if leg.destination != leg.interface {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "the stream is sent to {}, not to the address of the interface it \
                             is to come in on ({})",
                            leg.destination, leg.interface
                        ),
                    ));
                }
                Some(net::open_unicast_receiver_at(leg.destination, leg.port)?)
            }
            Some(tell) if !leg.destination.is_multicast() => {
                match net::open_unicast_receiver_at(leg.destination, leg.port) {
                    Ok(socket) => Some(socket),
                    Err(error) if tell.port_shared => {
                        let why = match error.kind() {
                            io::ErrorKind::AddrInUse => "that address and port are in use",
                            io::ErrorKind::AddrNotAvailable => {
                                "that address is not one of this machine's"
                            }
                            _ => "the system refused it",
                        };
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "the leg sent to {}:{} cannot be told from another leg on that \
                                 port: its socket cannot be bound to its own address, as {why} \
                                 ({error})",
                                leg.destination, leg.port
                            ),
                        ));
                    }
                    Err(_) => None,
                }
            }
            _ => None,
        };
        let bound_to_own = own.is_some();
        let (socket, how) = match own {
            Some(socket) => (
                socket,
                net::GroupJoin {
                    source_specific: false,
                    warning: None,
                },
            ),
            None => {
                net::open_receiver_from(leg.destination, leg.port, leg.interface, true, joined_for)?
            }
        };
        net::enable_rx_timestamps(&socket);
        let sent_to = (leg.redundant.is_some()
            && (leg.destination.is_multicast() || bound_to_own)
            && net::enable_destination_address(&socket))
        .then_some(leg.destination);
        let held = match leg.held {
            true if !net::enable_destination_address(&socket) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "this system does not say on which interface a packet came in",
                ))
            }
            true => Some(Holders::of(leg.interface)),
            false => None,
        };
        let mut membership = if ssm {
            Membership::joined_from(leg.destination, leg.interface, &allowed, &how)
        } else {
            Membership::joined(leg.destination, leg.interface)
        };
        // It will be told of every packet: silent until the first.
        membership.heard(i64::MIN);
        Ok((
            LegSocket {
                socket,
                membership,
                allowed,
                sent_to,
                held,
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
    ///
    /// On a leg of two or more, also a packet said to be sent to another
    /// address than the leg's (see [`LegSocket::open`]), and on one held to
    /// its interface, one that came in on another. Read at `now_ns`.
    fn foreign(&mut self, addressing: &net::Addressing, now_ns: i64) -> bool {
        let elsewhere = self
            .sent_to
            .is_some_and(|own| addressing.destination.is_some_and(|to| to != own));
        elsewhere
            || self
                .held
                .as_mut()
                .is_some_and(|held| !held.take(addressing.interface, now_ns))
            || !self.allowed.is_empty()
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

/// Least time between two looks at the legs of a merged stream (see
/// [`LegWatch`]): 5 ms.
const LOOK_EVERY_NS: i64 = 5_000_000;

/// A transit beyond this many seconds is the stream being re-anchored,
/// not a transit: as the receiver's own range leaves it out.
const MAX_TRANSIT_S: i64 = 10;

/// Notes a packet of the stream for the reports to its sender, if there
/// are any.
fn note(tally: &mut Option<Tally>, packet: &[u8], addressing: &net::Addressing, arrival: i64) {
    if let (Some(tally), Some(source)) = (tally, addressing.source) {
        tally.packet(packet, *source.ip(), arrival);
    }
}

/// The receiving thread's own state for a stream on two or more legs.
struct Merging {
    merger: Merger,
    watch: LegWatch,
    shared: Arc<Legs>,
    /// Whose packets each leg brings.
    whose: LegSenders,
    /// Each leg's packets left out for their source.
    foreign: [u64; MAX_LEGS],
    /// Where each leg's copies of the stream come from, as the anchor is
    /// told ([`Reanchoring::set_senders`]).
    senders: [Option<IpAddr>; MAX_LEGS],
    /// The leg whose socket is looked at first on the next read.
    next: usize,
    /// Until when each leg's socket is left alone after a read failed.
    rest_until: [i64; MAX_LEGS],
    /// Since when every leg's interface is gone, while it is.
    all_away_since: Option<i64>,
    last_look: i64,
    /// The slower leg's transit against the network allowance.
    allowance: AllowanceCheck,
    /// How far apart the legs bring the stream, for its recovered clock.
    times: LegTimes,
    /// The SSRC of the last packet the receiver took: only copies of it
    /// are the stream's.
    playing_ssrc: Option<u32>,
}

/// How long after both legs are first heard their transits are measured
/// against the network allowance: the 200 ms a player settles in.
const ALLOWANCE_SETTLE_NS: i64 = 200_000_000;

/// Kept over the slower leg's measured transit, as a single leg's
/// automatic offset keeps it (`playout`'s spare).
const ALLOWANCE_SPARE_MS: f64 = 5.0;

/// The slower leg's transit, measured while two or more legs are first
/// heard (ST 2022-7 design: "at least the slower leg's measured transit
/// high-water plus the spare"), against the session's network allowance
/// ([`RedundancyOptions::network_allowance_ms`], the cap the PM ruled on:
/// the allowance never grows past it, so that the delay is known at the
/// start). When the measure needs more, it is said
/// ([`ReceiveEvent::NetworkAllowanceCapped`]), once in the session.
///
/// Measured only while the stream is timed by PTP: a session timed from
/// its packets has no transit by PTP. Each time it is timed by PTP again
/// (at the start, or retimed), it is measured afresh. Plain values:
/// allocates nothing.
#[derive(Debug, Clone, Copy)]
struct AllowanceCheck {
    /// The allowance, in frames.
    cap_frames: i64,
    /// The spare, in frames.
    spare_frames: i64,
    rate: i64,
    /// Whether the stream is timed by PTP now.
    by_ptp: bool,
    /// When a second leg's transit was first noted, since timed by PTP.
    from: Option<i64>,
    /// Each leg's highest transit (frames) since then, while measuring.
    high: [Option<i32>; MAX_LEGS],
    /// Measured and judged, since timed by PTP.
    judged: bool,
    /// The need beyond the allowance was said: never said again.
    said: bool,
}

impl AllowanceCheck {
    fn new(allowance_ms: f64, rate: u32) -> Self {
        AllowanceCheck {
            cap_frames: (allowance_ms * rate as f64 / 1000.0).round() as i64,
            spare_frames: (ALLOWANCE_SPARE_MS * rate as f64 / 1000.0).round() as i64,
            rate: rate.max(1) as i64,
            by_ptp: true,
            from: None,
            high: [None; MAX_LEGS],
            judged: false,
            said: false,
        }
    }

    /// Whether the stream is timed by PTP (`true`) or from its packets,
    /// as of the packet now taken. A change starts the measure over: none
    /// while timed from packets, a fresh one once timed by PTP again.
    fn timed_by_ptp(&mut self, by_ptp: bool) {
        if by_ptp != self.by_ptp {
            self.by_ptp = by_ptp;
            self.from = None;
            self.high = [None; MAX_LEGS];
            self.judged = false;
        }
    }

    /// Leg `leg` brought a copy at local `now_ns` `transit` frames after
    /// its timestamp.
    fn note(&mut self, leg: usize, transit: i32, now_ns: i64) {
        if !self.by_ptp || self.judged || self.said || leg >= MAX_LEGS {
            return;
        }
        if self
            .from
            .is_some_and(|from| now_ns.saturating_sub(from) > ALLOWANCE_SETTLE_NS)
        {
            return;
        }
        let high = &mut self.high[leg];
        *high = Some(high.map_or(transit, |h| h.max(transit)));
        if self.from.is_none() && self.high.iter().filter(|h| h.is_some()).count() >= 2 {
            self.from = Some(now_ns);
        }
    }

    /// At local `now_ns`: once the measure is over, what to say of it,
    /// once in the session.
    fn judge(&mut self, now_ns: i64) -> Option<ReceiveEvent> {
        let from = self.from?;
        if !self.by_ptp || self.judged || now_ns.saturating_sub(from) <= ALLOWANCE_SETTLE_NS {
            return None;
        }
        self.judged = true;
        let slower = self.high.iter().flatten().max().copied()? as i64;
        let needed = slower + self.spare_frames;
        if self.said || needed <= self.cap_frames {
            return None;
        }
        self.said = true;
        Some(ReceiveEvent::NetworkAllowanceCapped {
            needed_ns: needed * 1_000_000_000 / self.rate,
            allowance_ns: self.cap_frames * 1_000_000_000 / self.rate,
        })
    }
}

/// A packet's timestamp and SSRC.
fn stamp_and_ssrc(packet: &[u8]) -> Option<(u32, u32)> {
    let word = |at: usize| Some(u32::from_be_bytes(packet.get(at..at + 4)?.try_into().ok()?));
    Some((word(4)?, word(8)?))
}

impl Merging {
    /// A copy of a packet, which leg `leg` brought: the time to give the
    /// stream's recovered clock, which `clocks` holds, as its arrival, if it
    /// is the first (see [`crate::leg_times`]). `taken`: the receiver took
    /// it, and whether the sender began again with it. A later copy is only
    /// measured, if it is of the stream the receiver has taken.
    fn heard(
        &mut self,
        leg: usize,
        packet: &[u8],
        arrival_ns: i64,
        clocks: &Clocks,
        taken: Option<bool>,
    ) -> i64 {
        let Some((timestamp, ssrc)) = stamp_and_ssrc(packet) else {
            return arrival_ns;
        };
        match taken {
            Some(restarted) => {
                self.playing_ssrc = Some(ssrc);
                if restarted {
                    self.times.restarted();
                }
            }
            None if self.playing_ssrc != Some(ssrc) => return arrival_ns,
            None => {}
        }
        let lag_ns = clocks.lag_ns(arrival_ns, timestamp, self.merger.sample_rate());
        self.times.packet(leg, arrival_ns, timestamp, lag_ns)
    }

    /// Leg `leg`'s counts, published.
    fn publish(&self, leg: usize) {
        let mut counts = self.merger.leg_counts(leg);
        counts.foreign = self.foreign[leg];
        self.shared.counts[leg].write(counts.words());
    }

    /// Looks at the legs (at most every [`LOOK_EVERY_NS`]), saying what
    /// changed in `events`, and publishes their states and counts.
    fn look(&mut self, now_ns: i64, events: &Mutex<EventLog>) {
        if now_ns.saturating_sub(self.last_look) < LOOK_EVERY_NS {
            return;
        }
        self.last_look = now_ns;
        self.watch.look(now_ns, &mut self.merger, |event| {
            recover(events).push(event)
        });
        if let Some(event) = self.allowance.judge(now_ns) {
            recover(events).push(event);
        }
        for (leg, asked) in self.shared.follow.iter().enumerate() {
            if asked.load(Ordering::Relaxed) != 0 {
                let address = asked.swap(0, Ordering::Relaxed) as u32;
                self.whose.name(leg, Ipv4Addr::from_bits(address));
            }
        }
        self.whose.look(&mut self.merger, now_ns, |event| {
            recover(events).push(event)
        });
        for (leg, state) in self.shared.states.iter().enumerate() {
            self.shared.senders[leg].write(LegSender::of(&self.whose, leg).words());
            state.store(
                state_byte(self.merger.leg_state(leg, now_ns)),
                Ordering::Relaxed,
            );
            self.publish(leg);
        }
        self.shared
            .protected
            .store(self.watch.protected(), Ordering::Relaxed);
    }

    /// Offers a packet that came on leg `leg` to the merger, noting its
    /// transit (`now`: the arrival as a media timestamp) and where it came
    /// from for the leg, and publishing the leg's counts. Only
    /// [`Offer::First`] and [`Offer::Pass`] go on to the receiver.
    fn offer(
        &mut self,
        leg: usize,
        packet: &[u8],
        arrival_ns: i64,
        now: Option<u32>,
        source: Option<IpAddr>,
        reanchoring: Option<&mut Reanchoring>,
    ) -> Offer {
        let from = source.and_then(|source| match source {
            IpAddr::V4(from) => Some(from),
            IpAddr::V6(_) => None,
        });
        let offer = (self.whose).offer(&mut self.merger, leg, packet, from, arrival_ns);
        if matches!(offer, Offer::First | Offer::Copy) {
            if let (Some(now), Some(stamp)) = (now, packet.get(4..8)) {
                let timestamp = u32::from_be_bytes([stamp[0], stamp[1], stamp[2], stamp[3]]);
                let transit = now.wrapping_sub(timestamp) as i32;
                let rate = self.merger.sample_rate() as i64;
                if (transit as i64).abs() <= MAX_TRANSIT_S * rate {
                    note_transit(&self.shared.transit[leg], transit);
                    self.allowance.note(leg, transit, arrival_ns);
                }
            }
            if source.is_some() && self.senders[leg] != source {
                self.senders[leg] = source;
                if let Some(reanchoring) = reanchoring {
                    reanchoring.set_senders(&self.senders);
                }
            }
        }
        self.publish(leg);
        offer
    }
}

/// How long a leg's socket is left alone after a read from it failed
/// other than by timing out: 50 ms, as one leg's is.
const REST_NS: i64 = 50_000_000;

impl Merging {
    /// Leg `leg`'s read failed at `now_ns`: its socket is left alone for
    /// [`REST_NS`], so that a broken socket does not hold up the others.
    fn rest(&mut self, leg: usize, now_ns: i64) {
        self.rest_until[leg] = now_ns.saturating_add(REST_NS);
    }

    /// Whether leg `leg`'s socket is being left alone at `now_ns`.
    fn resting(&self, leg: usize, now_ns: i64) -> bool {
        now_ns < self.rest_until[leg]
    }

    /// Waits up to 50 ms for any leg's socket to have a datagram, looking
    /// at them in turn so that no leg starves another (and not at one
    /// resting after a failed read), and reads one from the first that
    /// has: the leg read from, with the datagram. `None` and a timeout
    /// when none had one; `None` and the error when the wait itself
    /// failed, after waiting 50 ms (so that a wait that keeps failing is
    /// not a spin). With every leg resting, waits for the first to be done.
    /// Allocates nothing.
    fn read(
        &mut self,
        legs: &[LegSocket],
        buf: &mut [u8],
        now_ns: i64,
    ) -> (Option<usize>, io::Result<(net::Received, net::Addressing)>) {
        let count = legs.len();
        let mut order = [(0, &legs[0].socket); MAX_LEGS];
        let mut waited = 0;
        for k in 0..count {
            let leg = (self.next + k) % count;
            if !self.resting(leg, now_ns) {
                order[waited] = (leg, &legs[leg].socket);
                waited += 1;
            }
        }
        if waited == 0 {
            let rested = self.rest_until[..count].iter().min().copied();
            let wait = rested.map_or(REST_NS, |until| until.saturating_sub(now_ns));
            std::thread::sleep(Duration::from_nanos(wait.clamp(0, REST_NS) as u64));
            return (None, Err(io::ErrorKind::TimedOut.into()));
        }
        let mut sockets = [&legs[0].socket; MAX_LEGS];
        for (socket, (_, waited_on)) in sockets.iter_mut().zip(&order[..waited]) {
            *socket = waited_on;
        }
        match net::wait_readable(&sockets[..waited], Duration::from_millis(50)) {
            Ok(Some(k)) => {
                let leg = order[k].0;
                self.next = (leg + 1) % count;
                (Some(leg), net::recv_addressed(&legs[leg].socket, buf))
            }
            Ok(None) => (None, Err(io::ErrorKind::TimedOut.into())),
            // Not a spin either: a wait that keeps failing (the system out
            // of memory for it, say) is tried again every 50 ms.
            Err(error) => {
                std::thread::sleep(Duration::from_millis(REST_NS as u64 / 1_000_000));
                (None, Err(error))
            }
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
    /// See [`ReceiveSession::sync_failures`].
    sync_failures: Arc<AtomicU32>,
    /// The last sync failure's rate, as an `f64`'s bits, for
    /// [`Why::SyncFailure`].
    sync_ppm: Arc<AtomicU64>,
    /// Set by [`ReceiveSession::return_to_ptp`], taken by the receiving
    /// thread.
    return_asked: Arc<AtomicBool>,
    clock: Arc<dyn ClockSource>,
    media: MediaClock,
    anchor: MediaAnchor,
    events: Arc<Mutex<EventLog>>,
    ended: Arc<Mutex<Option<String>>>,
    read_behind_frames: u32,
    reader: RingReader,
    channels: RingChannels,
    /// See [`ReceiveSession::transit_seen`].
    transit_seen: SeenReader,
    receiver: Arc<Mutex<Receiver>>,
    counts: CountsReader,
    /// AM824 streams only: the AES3 signals' state.
    status: Option<StatusReader>,
    running_late: Arc<AtomicU32>,
    settled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Each leg's failure, if it is failing (see [`ReceiveSession::health`]).
    failures: Arc<[Mutex<Option<String>>]>,
    last_packet: Arc<AtomicI64>,
    /// Packets left out for their source (see [`ReceiveSession::start_from`]).
    foreign: Arc<AtomicU64>,
    /// See [`ReceiveSession::dropped_descriptions`].
    dropped_descriptions: Arc<AtomicU64>,
    /// See [`ReceiveSession::refused_source_lists`]: those the receiving
    /// thread refused, and those the description's own thread did.
    refused_sources: Arc<AtomicU64>,
    refused_described: Arc<AtomicU64>,
    /// See [`ReceiveSession::source_warning`], by leg.
    source_warnings: Arc<[Mutex<Option<String>>]>,
    /// For a stream received on two or more legs.
    legs: Option<Arc<Legs>>,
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
            &[LegPlan::of(interface, stream, check)],
            stream,
            &MediaClockKind::from_stream(stream),
            ptp,
            options,
            DescriptionSource::Fixed,
            None,
        )
    }

    /// As [`ReceiveSession::start_described`], for a stream whose
    /// description has an include-mode source filter naming `sources`
    /// ([`anyway_stream_proto::sdp::Sdp::include_sources`] reads them): the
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
        let ReceiveTarget {
            interface,
            stream,
            held,
        } = target;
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
        if held && interface.is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a stream is to be taken only as it comes in on its interface, but none is \
                 named: 0.0.0.0 stands for any",
            ));
        }
        let legs = [LegPlan {
            held: held && !stream.destination.is_multicast(),
            ..LegPlan::of(interface, stream, check)
        }];
        Self::start_on(&legs, stream, clock, options, &media_clock, source, None)
    }

    /// Receives one stream sent on two or more legs (SMPTE ST 2022-7: the
    /// same RTP packets over two networks, or to two groups on one), each
    /// on its own interface, and plays each packet from whichever leg
    /// brings it first: a loss on one leg is filled
    /// from another, and a leg that fails costs nothing while another
    /// brings the stream within the receiver class's bound.
    ///
    /// `legs` (2 to 4) normally come from the description's duplicated
    /// sections ([`anyway_stream_proto::sdp::Duplicates::streams`] with
    /// [`Leg::from_sdp`]); each has its own address, port and sources. The
    /// legs must agree on encoding, rate, channels, payload type, packet
    /// time and media clock offset, and two legs at the same group and
    /// port must name sources that tell them apart: otherwise refused
    /// (InvalidInput). So is Class C, not yet received, and a
    /// `description` that names sources (they are each leg's). The rest
    /// is as [`ReceiveSession::start_with`], for the first leg's stream:
    /// what it is timed by, and where its description is read again (on
    /// the first leg's interface).
    ///
    /// What changes from one leg:
    /// - each leg's counts ([`ReceiveSession::leg_counts`]); the session's
    ///   [`ReceiveSession::counts`] are those of the stream played, after
    ///   the merge: `lost` is what every leg lost, and `reordered`
    ///   includes packets one leg lost that a slower leg brought;
    /// - each leg's state is said ([`ReceiveEvent::LegSilent`] and the
    ///   others), and whether the stream is protected
    ///   ([`ReceiveSession::protected`]);
    /// - one leg's interface going away holds nothing
    ///   ([`ReceiveEvent::LegInterfaceGone`]); only every leg's does
    ///   ([`ReceiveEvent::InterfaceGone`]);
    /// - the session is failing ([`ReceiveSession::health`]) only while
    ///   every leg fails; one leg's failure is its own
    ///   ([`ReceiveSession::leg_health`]);
    /// - a recording reads [`RedundancyOptions::network_allowance_ms`]
    ///   behind the clock by default, and a player should allow that
    ///   much: [`crate::playout::LinkOffset::redundant`], with
    ///   `network_frames` that many milliseconds of the stream's rate. The
    ///   session does not make the player's offset; a host that uses
    ///   [`crate::playout::LinkOffset::automatic`] instead lets late audio
    ///   raise it, which is the gap the second leg is there to prevent;
    /// - each unicast leg's socket is bound to its own address (it must
    ///   be one of this machine's when another leg uses its port), and
    ///   where the system says where each packet was sent (Linux, macOS)
    ///   a leg takes only what was sent to its own address or group.
    ///
    /// # Trust
    ///
    /// Both networks must be trusted, and a leg is not a defence against
    /// the other. A host that can send to one leg can lie on it, and one
    /// lying leg can:
    /// - carry the stream ahead (up to the ring in one step, or further
    ///   in chained steps), so that the honest leg's packets come behind
    ///   the stream and, past the ring, are stale: the honest leg then no
    ///   longer delivers the stream, and the liar may take it anywhere,
    ///   for the rest of the session, while the honest leg is healthy;
    /// - substitute audio with copies that come first;
    /// - take the stream elsewhere while the honest leg is down.
    ///
    /// `Disagreement::Stop` turns byte disagreements between legs into
    /// a stop; only authenticated audio defends fully. So a second leg on
    /// a less trusted network (a shared or contractor VLAN) does not leave
    /// the trusted leg in charge: either leg can take over the stream.
    ///
    /// The check that a leg takes only what was sent to its own address
    /// or group exists on Linux and macOS only. On Windows it is off. A
    /// multicast leg's socket is bound to `0.0.0.0` (Windows cannot bind a
    /// group address), so a unicast datagram to its port, arriving on any
    /// interface, can be counted as that leg's; a unicast leg is bound to
    /// its own address and is not open to this. A host on one network can
    /// then feed what is counted as another multicast leg, so the per-leg
    /// counts and states are not evidence of which network a packet came
    /// from.
    pub fn start_redundant(
        legs: &[Leg],
        clock: ReceiveClock,
        options: ReceiveOptions,
        redundancy: RedundancyOptions,
        description: StreamDescription,
    ) -> io::Result<ReceiveSession> {
        let refuse = |why: String| Err(io::Error::new(io::ErrorKind::InvalidInput, why));
        if !(2..=MAX_LEGS).contains(&legs.len()) {
            return refuse(format!(
                "{} legs given; a stream sent twice is received on 2 to {MAX_LEGS}",
                legs.len()
            ));
        }
        if !matches!(redundancy.class, ReceiverClass::A | ReceiverClass::B) {
            return refuse(format!(
                "receiver class {:?} is not received yet: A or B",
                redundancy.class
            ));
        }
        let StreamDescription {
            source,
            media_clock,
            sources,
            too_many_sources,
        } = description;
        if !sources.is_empty() || too_many_sources.is_some() {
            return refuse(
                "the description names sources: each leg's are given on the leg (Leg::sources)"
                    .to_string(),
            );
        }
        let first = &legs[0].stream;
        for (n, leg) in legs.iter().enumerate().skip(1) {
            let s = &leg.stream;
            let differs = [
                ("encoding", s.encoding != first.encoding),
                ("sample rate", s.sample_rate != first.sample_rate),
                ("channels", s.channels != first.channels),
                ("payload type", s.payload_type != first.payload_type),
                (
                    "packet time",
                    s.frames_per_packet != first.frames_per_packet,
                ),
                (
                    "media clock offset",
                    s.media_clock_offset != first.media_clock_offset,
                ),
            ];
            if let Some((what, _)) = differs.iter().find(|d| d.1) {
                return refuse(format!(
                    "leg {} differs from the first in its {what}",
                    n + 1
                ));
            }
        }
        for (n, a) in legs.iter().enumerate() {
            let shared = legs
                .iter()
                .enumerate()
                .any(|(other, l)| other != n && l.stream.port == a.stream.port);
            if a.stream.destination.is_unspecified() && shared {
                // Bound to every address, its socket would take any
                // other leg's packets on that port.
                return refuse(format!(
                    "a leg is sent to 0.0.0.0:{}, which takes every address on that port, and \
                     another leg uses that port, so their packets cannot be told apart: give \
                     the leg its own address or port",
                    a.stream.port
                ));
            }
        }
        for (n, a) in legs.iter().enumerate() {
            for b in &legs[n + 1..] {
                let same =
                    (a.stream.destination, a.stream.port) == (b.stream.destination, b.stream.port);
                let apart = !a.sources.is_empty()
                    && !b.sources.is_empty()
                    && a.sources.iter().all(|s| !b.sources.contains(s));
                if same && !a.stream.destination.is_multicast() {
                    // Sockets bound to one unicast address and port share
                    // its datagrams by the system's choice (a hash of
                    // each flow on Linux, undetermined on Windows), not
                    // by source: one leg's copies could go to the other's
                    // socket, which would leave them out.
                    return refuse(format!(
                        "two unicast legs are sent to {}:{}; the system shares such packets \
                         between the legs' sockets as it chooses, not by their source, so the \
                         legs cannot be told apart, even by their sources: send each leg to its \
                         own address or port",
                        a.stream.destination, a.stream.port
                    ));
                }
                if same && !apart {
                    return refuse(format!(
                        "two legs are sent to {}:{} with no sources that tell them apart; \
                         that is not received in this version",
                        a.stream.destination, a.stream.port
                    ));
                }
            }
        }
        let mut plans = Vec::with_capacity(legs.len());
        for (n, leg) in legs.iter().enumerate() {
            let count = leg.sources.len();
            let Some(allowed) = source_list(leg.sources.clone()) else {
                return refuse(format!(
                    "a leg names {count} sources; at most {MAX_SOURCES} are taken"
                ));
            };
            let check = SourceCheck {
                allowed,
                join: leg.join,
            };
            let port_shared = legs
                .iter()
                .enumerate()
                .any(|(other, l)| other != n && l.stream.port == leg.stream.port);
            let tell = RedundantLeg {
                mid: leg.mid.clone(),
                port_shared,
            };
            plans.push(LegPlan::of_redundant(
                leg.interface,
                &leg.stream,
                check,
                tell,
            ));
        }
        Self::start_on(
            &plans,
            first,
            clock,
            options,
            &media_clock,
            source,
            Some(redundancy),
        )
    }

    /// Starts receiving `stream` on `legs`, timed as `clock` allows.
    fn start_on(
        legs: &[LegPlan],
        stream: &StreamInfo,
        clock: ReceiveClock,
        options: ReceiveOptions,
        media_clock: &MediaClockKind,
        source: DescriptionSource,
        redundancy: Option<RedundancyOptions>,
    ) -> io::Result<ReceiveSession> {
        match clock {
            ReceiveClock::Ptp(ptp) => {
                Self::start_checked(legs, stream, media_clock, ptp, options, source, redundancy)
            }
            ReceiveClock::Host(clock) => {
                Self::refuse_wide(stream)?;
                let (timing, timed_by) = if options.stream_clock {
                    (Timing::Stream { why: Why::Asked }, None)
                } else if !media_clock.follows_reference() {
                    (
                        Timing::Stream {
                            why: Why::from_media_clock(media_clock),
                        },
                        Some((clock, None)),
                    )
                } else {
                    (Timing::Ptp, Some((clock, None)))
                };
                Self::launch(
                    legs,
                    stream,
                    media_clock,
                    timed_by,
                    timing,
                    options,
                    source,
                    redundancy,
                )
            }
        }
    }

    fn start_checked(
        legs: &[LegPlan],
        stream: &StreamInfo,
        media_clock: &MediaClockKind,
        ptp: Option<Arc<PtpService>>,
        options: ReceiveOptions,
        source: DescriptionSource,
        redundancy: Option<RedundancyOptions>,
    ) -> io::Result<ReceiveSession> {
        Self::refuse_wide(stream)?;
        // The stream's timestamps mean something only against the clock it
        // names. Where that clock cannot be had, or cannot be trusted (over
        // Wi-Fi, say), the stream is timed from its own packets instead.
        let names_ptp = match stream.ref_clock {
            // PTP in another domain than the service's is another clock
            // (AES67 clause 8.2). The grandmaster it names is not compared:
            // within a domain the service follows whichever leader the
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
        Self::launch(
            legs,
            stream,
            media_clock,
            timed_by,
            timing,
            options,
            source,
            redundancy,
        )
    }

    fn refuse_wide(stream: &StreamInfo) -> io::Result<()> {
        use anyway_stream_proto::sdp::{ring_bytes, MAX_RING_BYTES, MAX_SAMPLE_RATE};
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

    /// Starts receiving `stream` on `legs`: on one as ever, or on two or
    /// more (`redundancy` then given), merging the copies that come over
    /// them (see [`crate::merge`]).
    #[allow(clippy::too_many_arguments)]
    fn launch(
        legs: &[LegPlan],
        stream: &StreamInfo,
        media_clock: &MediaClockKind,
        timed_by: Option<TimedBy>,
        timing: Timing,
        options: ReceiveOptions,
        source: DescriptionSource,
        redundancy: Option<RedundancyOptions>,
    ) -> io::Result<ReceiveSession> {
        let Some(first) = legs.first().filter(|_| legs.len() <= MAX_LEGS) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} legs given; from 1 to {MAX_LEGS} are taken", legs.len()),
            ));
        };
        let interface = first.interface;
        let redundancy = redundancy.filter(|_| legs.len() > 1);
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
                    // Behind the slower leg too, on two or more.
                    redundancy.map_or(NETWORK_ALLOWANCE_MS, |r| r.network_allowance_ms())
                }));

        // Twice the furthest the playout offset can be raised to, which
        // is further when the stream is timed from its own packets.
        let capacity_frames =
            (rate as usize / if stream_timed { 1 } else { 2 }).max(read_behind_frames as usize * 2);
        let mut receiver = Receiver::try_new(ReceiverConfig {
            payload_type: stream.payload_type,
            encoding: stream.encoding,
            channels: stream.channels as usize,
            sample_rate: rate,
            capacity_frames,
            used: options.used,
        })?;
        receiver.keep_float_bits(options.keep_float_bits);
        // On two or more legs, the copies are merged before the receiver
        // sees them: its ring is the merger's window.
        let merging = redundancy.map(|redundancy| {
            let channels = stream.channels as usize;
            let merger = Merger::new(MergeConfig {
                legs: legs.len(),
                class: redundancy.class,
                // ST 2022-7:2019 Table 1: 270 Mbit/s and up.
                hbr: rate as u64 * stream.encoding.bits_per_sample() as u64 * channels as u64
                    >= 270_000_000,
                sample_rate: rate,
                payload_type: stream.payload_type,
                encoding: stream.encoding,
                channels,
                packet_frames: stream.frames_per_packet.max(1),
                ring_frames: capacity_frames,
                on_disagreement: Disagreement::FirstWins,
            });
            let watch = LegWatch::new(legs.len(), redundancy.class.pd_bound_ns(false));
            let allowance = AllowanceCheck::new(redundancy.network_allowance_ms(), rate);
            let times = LegTimes::new(rate, redundancy.class.pd_bound_ns(false));
            (merger, watch, allowance, times)
        });
        let shared_legs = merging.as_ref().map(|_| {
            Arc::new(Legs {
                counts: (0..legs.len())
                    .map(|_| Snapshot::new(LegCounts::default().words()))
                    .collect::<Vec<_>>()
                    .into(),
                transit: (0..legs.len())
                    .map(|_| AtomicU64::new(NO_TRANSIT))
                    .collect(),
                states: (0..legs.len()).map(|_| AtomicU8::new(0)).collect(),
                protected: AtomicBool::new(false),
                senders: (0..MAX_LEGS)
                    .map(|_| Snapshot::new([0; LEG_SENDER_WORDS]))
                    .collect(),
                follow: (0..MAX_LEGS).map(|_| AtomicU64::new(0)).collect(),
                filtered: legs
                    .iter()
                    .map(|l| AtomicBool::new(!l.check.allowed.is_empty()))
                    .collect(),
            })
        });
        // Audio is read without this lock, and the counts can be; it
        // guards only the old counters.
        let reader = receiver.reader();
        let channels = receiver.channels();
        let counts = receiver.counts_reader();
        let am824_status = receiver.status_reader();
        let receiver = Arc::new(Mutex::new(receiver));

        // Each leg's socket, opened and its group joined, with what it
        // says of the sources it was joined for.
        let mut leg_sockets = Vec::with_capacity(legs.len());
        let mut warnings = Vec::with_capacity(legs.len());
        for leg in legs {
            let (leg_socket, said) = LegSocket::open(leg)?;
            leg_sockets.push(leg_socket);
            warnings.push(Mutex::new(said));
        }
        let source_warnings: Arc<[Mutex<Option<String>>]> = warnings.into();
        // Each unicast leg's reports to its sender. They end, with a
        // goodbye, with the receiving thread, however it ends. A stream
        // is received without them if their thread cannot be started.
        let mut reporters = Vec::with_capacity(legs.len());
        let mut tallies = Vec::with_capacity(legs.len());
        for leg in legs {
            let started = (!options.no_reports && !leg.destination.is_multicast())
                .then(|| {
                    let to = SocketAddrV4::new(leg.destination, leg.port);
                    Reporter::start(leg.interface, to, leg.check.allowed.clone(), rate).ok()
                })
                .flatten();
            let (reporter, tally) = started.unzip();
            reporters.push(reporter);
            tallies.push(tally);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let failures: Arc<[Mutex<Option<String>>]> = (0..legs.len())
            .map(|_| Mutex::new(None))
            .collect::<Vec<_>>()
            .into();
        let last_packet = Arc::new(AtomicI64::new(NO_PACKET));
        let foreign = Arc::new(AtomicU64::new(0));
        let (seen, transit_seen) = Seen::new();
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
        // it is sent to; one described as sent to another machine is said,
        // for each leg.
        for (n, leg) in legs.iter().enumerate() {
            let address = leg.destination;
            let said_before = legs[..n].iter().any(|l| l.destination == address);
            if !address.is_multicast() && !said_before && !crate::link::address_assigned(address) {
                recover(&events).push(ReceiveEvent::NotThisMachinesAddress { address });
            }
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
            // Each leg's sources are read from its own section.
            let sections: Vec<LegSection> = legs
                .iter()
                .filter_map(|l| {
                    let tell = l.redundant.as_ref()?;
                    Some(LegSection {
                        mid: tell.mid.clone(),
                        group: l.destination,
                    })
                })
                .collect();
            let watch = match DescriptionWatch::start_trusting(
                interface, &source, stream, trust, &sections,
            ) {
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
        let sync_failures = Arc::new(AtomicU32::new(0));
        let sync_ppm = Arc::new(AtomicU64::new(0));
        let return_asked = Arc::new(AtomicBool::new(false));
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
            let source_warnings = source_warnings.clone();
            let origin = stream.origin;
            let filtered: Vec<bool> = legs.iter().map(|l| !l.check.allowed.is_empty()).collect();
            let mut merging = merging.map(|(merger, watch, allowance, times)| Merging {
                merger,
                watch,
                allowance,
                times,
                playing_ssrc: None,
                shared: shared_legs.clone().expect("made with the merger"),
                whose: LegSenders::new(origin, filtered.iter().copied()),
                foreign: [0; MAX_LEGS],
                senders: [None; MAX_LEGS],
                next: 0,
                rest_until: [i64::MIN; MAX_LEGS],
                all_away_since: None,
                last_look: i64::MIN,
            });
            let mut legs = leg_sockets;
            let realtime = realtime.clone();
            let events = events.clone();
            let ended = ended.clone();
            let retire = am824_status.clone();
            let retire_on_exit = RetireOnExit(am824_status.clone());
            let failures = failures.clone();
            let last_packet = last_packet.clone();
            let receiver = receiver.clone();
            let clock = clock.clone();
            let timing_now = timing_now.clone();
            let settled = settled.clone();
            let running_late = running_late.clone();
            let stop = stop.clone();
            // The clock played by when the stream is timed from its
            // packets (`recovering`), and the one kept running beside PTP
            // (`spare`). Made here, so the receiving thread does not
            // allocate when a stream is retimed. One of the two always
            // holds a clock.
            let mut clocks = Clocks {
                recovering: stream_timed.then(|| StreamClock::new(rate, options.hold_delay)),
                spare: (!stream_timed).then(|| StreamClock::new(rate, options.hold_delay)),
            };
            // Whether the sender's clock is this network's PTP time, while
            // the stream is timed by PTP (see `sync_watch`).
            let mut sync = SyncWatch::new();
            let mut seen = seen;
            let sync_failures = sync_failures.clone();
            let sync_ppm = sync_ppm.clone();
            let return_asked = return_asked.clone();
            let retime_on_failure = options.on_sync_failure == OnSyncFailure::Retime;
            std::thread::Builder::new()
                .name("rtp-receive".into())
                .spawn(move || {
                    // However the thread ends (a panic included), its
                    // AES3 state is no longer written.
                    let _retire_on_exit = retire_on_exit;
                    let _reporters = reporters;
                    let mut tallies = tallies;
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
                                   clocks: &mut Clocks|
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
                                    // Its AES3 state is no longer written:
                                    // a new session has the stream's.
                                    if let Some(status) = &retire {
                                        status.retire();
                                    }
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
                                    // On a sync failure the sender's clock
                                    // is the same: the one that has followed
                                    // it beside PTP is played by as it is.
                                    let kept =
                                        matches!(retime, Retime::Arrival(Why::SyncFailure { .. }));
                                    clocks.retime(arrival, kept, rate, options.hold_delay);
                                    let followed = clocks.recovering.as_ref().filter(|_| kept);
                                    match followed {
                                        Some(clock) => recovered.publish_from(clock),
                                        None => recovered.publish(None),
                                    }
                                    running_late.store(
                                        followed.map_or(0, |c| {
                                            (c.lateness_ns() * rate as i64 / 1_000_000_000) as u32
                                        }),
                                        Ordering::Relaxed,
                                    );
                                    settled.store(
                                        followed.is_some_and(StreamClock::settled),
                                        Ordering::Relaxed,
                                    );
                                    clock.arrival.store(arrival, Ordering::Release);
                                    if let Retime::Arrival(Why::SyncFailure { ppm }) = retime {
                                        sync_ppm.store(ppm.to_bits(), Ordering::Release);
                                    }
                                    timing_now.store(
                                        match retime {
                                            Retime::Arrival(Why::SenderMediaClock) => {
                                                RETIMED_SENDER
                                            }
                                            Retime::Arrival(Why::SyncFailure { .. }) => {
                                                RETIMED_SYNC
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
                    // The offset the sync watch's transits were read at,
                    // and the PTP clock's state as last read.
                    let mut sync_offset = None;
                    let mut ptp_state = None;
                    let mut stalled_record = false;
                    // The clock played by was told of a packet: published,
                    // with how late packets run and what the paths need.
                    let tell = |clocks: &Clocks, merging: Option<&Merging>| {
                        let Some(recovering) = &clocks.recovering else {
                            return;
                        };
                        recovered.publish_from(recovering);
                        settled.store(recovering.settled(), Ordering::Relaxed);
                        let late = recovering.lateness_ns();
                        let late = merging.map_or(late, |m| m.times.allow_ns(late));
                        let late = late * rate as i64 / 1_000_000_000;
                        running_late.store(late as u32, Ordering::Relaxed);
                    };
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
                                let end = act(actions, &mut media, &mut clocks);
                                for event in noticed.drain(..) {
                                    recover(&events).push(event);
                                }
                                if end {
                                    break 'receiving;
                                }
                            }
                        }
                        // A description read again that names other
                        // sources: the group is joined for them, each
                        // leg's from its own section.
                        for (n, leg) in legs.iter_mut().enumerate() {
                            if !leg.ssm {
                                continue;
                            }
                            while let Some((from, sources)) =
                                watch.as_ref().and_then(|w| w.take_sources(n))
                            {
                                let joined = follow_sources(
                                    reanchoring.as_ref(),
                                    &mut leg.membership,
                                    &leg.socket,
                                    &mut leg.allowed,
                                    &source_warnings[n],
                                    &events,
                                    &refused_sources,
                                    from,
                                    sources,
                                );
                                // Joined again for other sources: what the
                                // leg brings now has to bring the stream
                                // again to count as its path.
                                if joined {
                                    if let Some(merging) = &mut merging {
                                        merging.merger.note_rejoined(n);
                                        let filtered = !leg.allowed.is_empty();
                                        merging.whose.sources_followed(n, filtered);
                                        merging.shared.filtered[n]
                                            .store(filtered, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        // At most once a second: is the interface still
                        // there? Gone, the playout holds and the gap is
                        // not loss; back, the group is joined again. On
                        // two or more legs, only when every leg's is gone.
                        let now = net::local_now_ns();
                        for (n, leg) in legs.iter_mut().enumerate() {
                            if let Some(change) = leg.membership.poll(&leg.socket, now) {
                                let away = change == LinkChange::Gone;
                                let away_ns = leg.away_since.map_or(0, |since| now - since);
                                leg.away_since = away.then_some(now);
                                match &mut merging {
                                    None => {
                                        recover(&receiver).note_away(now);
                                        recover(&events).push(match change {
                                            LinkChange::Gone => ReceiveEvent::InterfaceGone,
                                            LinkChange::Back => {
                                                ReceiveEvent::InterfaceBack { away_ns }
                                            }
                                        });
                                        act(vec![Action::Away(away)], &mut media, &mut clocks);
                                    }
                                    Some(merging) => {
                                        if away {
                                            merging.merger.note_away(n);
                                        } else {
                                            merging.merger.note_rejoined(n);
                                        }
                                        recover(&events).push(if away {
                                            ReceiveEvent::LegInterfaceGone { leg: n }
                                        } else {
                                            ReceiveEvent::LegInterfaceBack { leg: n, away_ns }
                                        });
                                    }
                                }
                            }
                            if let Some(held) = &mut leg.held {
                                held.poll(now);
                            }
                            leg.note_join(&failures[n]);
                        }
                        if let Some(merging) = &mut merging {
                            let all_away = legs.iter().all(|l| l.away_since.is_some());
                            if all_away != merging.all_away_since.is_some() {
                                recover(&receiver).note_away(now);
                                recover(&events).push(match merging.all_away_since {
                                    None => ReceiveEvent::InterfaceGone,
                                    Some(since) => ReceiveEvent::InterfaceBack {
                                        away_ns: now - since,
                                    },
                                });
                                merging.all_away_since = all_away.then_some(now);
                                act(vec![Action::Away(all_away)], &mut media, &mut clocks);
                            }
                            merging.look(now, &events);
                        }
                        // With where it came from: an announcement of the
                        // stream is acted on only from its sender's address.
                        // On two or more legs, from whichever leg has a
                        // packet, each in turn.
                        let (read_from, result) = match &mut merging {
                            None => (Some(0), net::recv_addressed(&legs[0].socket, &mut buf)),
                            Some(merging) => merging.read(&legs, &mut buf, now),
                        };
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
                            // Waited for once: a recorder stalled for long
                            // would else cost every packet a wait.
                            stalled_record &= cursor.recording();
                            let (mut waits, began) = (0, Instant::now());
                            while told.is_none() && cursor.recording() {
                                let waited =
                                    waits == RECORDING_WAITS || began.elapsed() >= RECORDING_WAIT;
                                if stalled_record || waited {
                                    stalled_record = true;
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
                        match read_from {
                            Some(n) => legs[n].note_read(failed, &failures[n]),
                            // No leg had anything: none waited on failed a
                            // read (or the wait failed, for all of them).
                            None => {
                                for (n, leg) in legs.iter_mut().enumerate() {
                                    if merging.as_ref().is_none_or(|m| !m.resting(n, now)) {
                                        leg.note_read(failed.clone(), &failures[n]);
                                    }
                                }
                            }
                        }
                        let waited_from = read_from;
                        let read_from = read_from.unwrap_or(0);
                        let (received, addressing) = match result {
                            // Left out for its source (see `start_from`).
                            Ok((_, addressing)) if legs[read_from].foreign(&addressing, now) => {
                                foreign.fetch_add(1, Ordering::Relaxed);
                                if let Some(merging) = &mut merging {
                                    merging.foreign[read_from] += 1;
                                }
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
                                // asked again every 50 ms. On two or more
                                // legs it rests alone while the others read
                                // on; a wait over them all that failed
                                // waits 50 ms itself (see `Merging::read`).
                                match (&mut merging, waited_from) {
                                    (Some(merging), Some(leg)) => merging.rest(leg, now),
                                    (Some(_), None) => {}
                                    (None, _) => std::thread::sleep(Duration::from_millis(50)),
                                }
                                continue;
                            }
                        };
                        let (length, arrival) = (received.length, received.arrival_ns);
                        legs[read_from].membership.heard(now);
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
                        // On two or more legs, only a packet's first copy
                        // goes on.
                        if let Some(merging) = &mut merging {
                            // Timed from its packets, there is no PTP
                            // transit to judge an allowance by; timed by
                            // PTP again, it is judged afresh.
                            merging.allowance.timed_by_ptp(!arrival_timed);
                            let offer = merging.offer(
                                read_from,
                                &buf[..length],
                                arrival,
                                arrival_timestamp,
                                addressing.source.map(|source| IpAddr::V4(*source.ip())),
                                reanchoring.as_mut(),
                            );
                            if !matches!(offer, Offer::First | Offer::Pass) {
                                if matches!(offer, Offer::Copy) {
                                    note(
                                        &mut tallies[read_from],
                                        &buf[..length],
                                        &addressing,
                                        arrival,
                                    );
                                    merging.heard(
                                        read_from,
                                        &buf[..length],
                                        arrival,
                                        &clocks,
                                        None,
                                    );
                                }
                                continue;
                            }
                        }
                        let (taken, restarted, came_late) = {
                            let mut receiver = recover(&receiver);
                            let before = receiver.counts();
                            let taken = receiver.push(&buf[..length], arrival, arrival_timestamp);
                            let after = receiver.counts();
                            let came_late = after.late > before.late;
                            (taken, restarts_between(&before, &after), came_late)
                        };
                        if matches!(taken, Ok(Some(_))) {
                            last_packet.store(arrival, Ordering::Relaxed);
                            note(
                                &mut tallies[read_from],
                                &buf[..length],
                                &addressing,
                                arrival,
                            );
                        }
                        // For the stream's own clock: a step in the
                        // arrivals is the path's while the headers run on.
                        let heard = Heard {
                            restarted: !restarted.is_empty(),
                            late: came_late,
                        };
                        if let Some(reanchoring) = &mut reanchoring {
                            let mut actions = Vec::new();
                            // A restart, a new offset, a hold or a retime:
                            // the sync watch's history starts again.
                            let offset_changed =
                                sync_offset.replace(media.offset) != Some(media.offset);
                            if !restarted.is_empty()
                                || offset_changed
                                || arrival_timed
                                || reanchoring.holding()
                            {
                                sync.reset();
                            }
                            // The second told is of one sender at one offset.
                            // Not begun anew by a hold: a sender too far off
                            // to be played is to be told of all the same.
                            if !restarted.is_empty() || offset_changed || arrival_timed {
                                seen.reset();
                            }
                            for kind in restarted {
                                actions.extend(reanchoring.restarted(arrival, kind, &mut noticed));
                            }
                            if return_asked.swap(false, Ordering::Relaxed) {
                                // Judged now, without waiting: a lock with a
                                // time and no more jitter than a wire gives.
                                let trusted =
                                    ptp_clock.as_ref().is_some_and(|c| c.clock().is_some())
                                        && status
                                            .as_ref()
                                            .is_none_or(|ptp| ptp.jitter_ns_now() <= NOISY_LOCK_NS);
                                reanchoring.set_ptp_ready(trusted);
                                // Refused: said as an event.
                                if let Ok(back) = reanchoring.return_to_ptp(&mut noticed) {
                                    actions.extend(back);
                                }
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
                                // Timed by PTP: is the sender's clock its
                                // time? A packet read while a sleep was
                                // being recorded is left out.
                                if !arrival_timed && !doubtful {
                                    let model = ptp_clock
                                        .as_ref()
                                        .and_then(|c| c.clock())
                                        .filter(|_| clocked);
                                    ptp_state =
                                        sync_state(status.as_deref(), model.is_some(), ptp_state);
                                    let transit = model.map(|model| {
                                        transit_ns(&media, model.ptp_ns(arrival), timestamp)
                                    });
                                    seen.note(arrival, transit);
                                    let found = ptp_state
                                        .and_then(|state| sync.packet(arrival, transit, state));
                                    if let Some(ppm) = found {
                                        sync_failures.fetch_add(1, Ordering::Relaxed);
                                        actions.extend(reanchoring.sync_failed(
                                            ppm,
                                            retime_on_failure,
                                            &mut noticed,
                                        ));
                                    }
                                }
                            }
                            let end = act(actions, &mut media, &mut clocks);
                            for event in noticed.drain(..) {
                                recover(&events).push(event);
                            }
                            if end {
                                break 'receiving;
                            }
                        }
                        if let Ok(Some(timestamp)) = taken {
                            let at = merging.as_mut().map_or(arrival, |merging| {
                                let packet = &buf[..length];
                                merging.heard(
                                    read_from,
                                    packet,
                                    arrival,
                                    &clocks,
                                    Some(heard.restarted),
                                )
                            });
                            if clocks.heard(at, timestamp, heard) {
                                tell(&clocks, merging.as_ref());
                            }
                        }
                    }
                })?
        };

        Ok(ReceiveSession {
            timing,
            timing_now,
            sync_failures,
            sync_ppm,
            return_asked,
            clock,
            media,
            anchor,
            events,
            ended,
            read_behind_frames,
            reader,
            channels,
            transit_seen,
            receiver,
            counts,
            status: am824_status,
            running_late,
            settled,
            stop,
            failures,
            last_packet,
            foreign,
            dropped_descriptions,
            refused_sources,
            refused_described,
            source_warnings,
            legs: shared_legs,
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
            RETIMED_SYNC => Timing::Stream {
                why: Why::SyncFailure {
                    ppm: f64::from_bits(self.sync_ppm.load(Ordering::Acquire)),
                },
            },
            _ => self.timing.clone(),
        }
    }

    /// How many synchronisation failures were found while the stream was
    /// timed by PTP ([`ReceiveEvent::SyncFailure`]): kept for the whole
    /// session, a return to PTP included.
    pub fn sync_failures(&self) -> u32 {
        self.sync_failures.load(Ordering::Relaxed)
    }

    /// The operator's way back: a stream retimed from its packets for a
    /// synchronisation failure ([`Why::SyncFailure`]) is played by PTP
    /// again, at the offset it was played by, with the next packet
    /// ([`ReceiveEvent::RetimedByPtp`]). Should its clock still not be PTP
    /// time, it is found again after a full history (about two minutes).
    ///
    /// False, and nothing asked, for a stream not retimed for a sync
    /// failure (`timing_now` is not [`Why::SyncFailure`]). True when asked;
    /// the receiving thread may still refuse, under the guards of the way
    /// back on a changed description, and then says why
    /// ([`ReceiveEvent::ReturnToPtpRefused`]): the stream is held or silent
    /// for a protected description, there is no PTP lock with a time and
    /// jitter under 1 ms, or its packets do not follow PTP at its offset.
    pub fn return_to_ptp(&self) -> bool {
        if self.timing_now.load(Ordering::Acquire) != RETIMED_SYNC {
            return false;
        }
        self.return_asked.store(true, Ordering::Relaxed);
        true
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

    /// Keeps the channels in `used` (from 0) from now on, and no others but
    /// those with a [`Tap`]:
    /// what [`ReceiveOptions::used`] says at the start. A channel added is
    /// silence until the next packet; that silence is not counted as loss,
    /// and the channels already kept play on untouched. Takes memory, so it
    /// is not for an audio thread. The memory of a channel no longer kept
    /// goes to one added in the same call, or is freed. Channels
    /// the stream does not have are passed over.
    ///
    /// # Errors
    ///
    /// OutOfMemory if the channels added would pass the program's limit
    /// ([`crate::ring::set_buffer_limit`]) or there is no memory for them;
    /// the channels kept are then those kept before.
    pub fn use_channels(&self, used: ChannelSet) -> io::Result<()> {
        self.channels.set(used)
    }

    /// What the stream's receive buffer takes now, in bytes, of what
    /// [`crate::ring::buffer_bytes`] counts for the whole program. Not for an
    /// audio thread: memory of channels let go of that a thread was at then
    /// is freed here.
    pub fn buffer_bytes(&self) -> usize {
        self.channels.bytes()
    }

    /// The channels kept now, of those the stream has: those in use, and
    /// those with a [`Tap`].
    pub fn used_channels(&self) -> ChannelSet {
        self.channels.held()
    }

    /// Channel `channel` (from 0) of the stream, for a
    /// [`relay`](crate::relay::relay) to send on. Refused when the stream
    /// has no such channel, is not at 48 kHz, or is not timed by PTP now:
    /// its timestamps could not be compared with a send's.
    ///
    /// The channel is kept for as long as the tap or a clone of it lives,
    /// whatever [`ReceiveSession::use_channels`] says: nobody else has to
    /// say that it is used. One not kept yet takes memory here, so this is
    /// not for an audio thread, and is refused if there is none.
    ///
    /// Such a channel has nothing from before this call, and a relay reads
    /// its shift back: it is silent for the whole shift and a packet. For a
    /// change of route with no gap, take the tap that long before giving it
    /// to [`RelayControl::set`](crate::relay::RelayControl::set).
    pub fn tap(&self, channel: u16) -> Result<Tap, TapError> {
        let channels = self.reader.channels() as u16;
        if channel >= channels {
            return Err(TapError::NoChannel {
                asked: channel,
                channels,
            });
        }
        if self.media.sample_rate != RELAY_RATE {
            return Err(TapError::Rate(self.media.sample_rate));
        }
        let began = matches!(self.timing, Timing::Ptp);
        if !timed_by_ptp(began, self.timing_now.load(Ordering::Acquire)) {
            return Err(TapError::NotPtp);
        }
        let claim = self.channels.claim(channel);
        let claim = claim.map_err(|error| TapError::NoRoom(error.to_string()))?;
        Ok(Tap::new(
            self.reader.clone(),
            Some(claim),
            self.anchor.clone(),
            began,
            self.timing_now.clone(),
            channel,
        ))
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

    /// AM824 streams only: a reader of each AES3 signal's channel status
    /// and mute state, for any thread, the card's included
    /// ([`StatusReader::try_read`] never waits). `None` for another
    /// encoding. Once the session has ended or stopped,
    /// [`StatusReader::is_retired`] says so: a new session (for a stream
    /// described again, say) has a reader of its own.
    pub fn status_reader(&self) -> Option<StatusReader> {
        self.status.clone()
    }

    /// How long the packets of the last whole second were under way by PTP
    /// (see [`TransitSeen`]): whether the sender is on this clock, whatever
    /// its description says of it. `None` until a second has passed with the
    /// clock locked, and for a stream timed from its packets, which says
    /// nothing of the clock. Any number may ask; nobody takes it from
    /// another.
    pub fn transit_seen(&self) -> Option<TransitSeen> {
        self.transit_seen
            .read()
            .filter(|_| matches!(self.timing_now(), Timing::Ptp))
    }

    /// The earliest and latest packets since last asked, in frames.
    pub fn take_transit(&self) -> Option<(i32, i32)> {
        recover(&self.receiver).take_transit()
    }

    /// How the session is doing: stopped once its thread has ended, for
    /// any reason (a panic in it included), failing while the last read
    /// from the network failed other than by timing out, or while joining
    /// the stream's group again after the interface came back fails (see
    /// [`crate::link::Membership::join_failure`]). On two or more legs,
    /// failing only while every leg fails, each leg's error said; one
    /// leg's failure alone is [`ReceiveSession::leg_health`]'s.
    pub fn health(&self) -> Health {
        if self.stopped() {
            return Health::Stopped;
        }
        if let [only] = &*self.failures {
            return match recover(only).clone() {
                Some(error) => Health::Failing { error },
                None => Health::Running,
            };
        }
        let mut errors = Vec::with_capacity(self.failures.len());
        for (leg, failure) in self.failures.iter().enumerate() {
            match recover(failure).clone() {
                Some(error) => errors.push(format!("leg {}: {error}", leg_name(leg))),
                None => return Health::Running,
            }
        }
        Health::Failing {
            error: format!("every leg fails ({})", errors.join("; ")),
        }
    }

    fn stopped(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
    }

    /// How leg `leg` (an index into the legs given, from 0) is doing:
    /// stopped once the session's thread has ended, failing while that
    /// leg's reads or its join fail, as [`ReceiveSession::health`] says of
    /// one leg. `None` for a leg the session does not have.
    pub fn leg_health(&self, leg: usize) -> Option<Health> {
        let failure = self.failures.get(leg)?;
        if self.stopped() {
            return Some(Health::Stopped);
        }
        Some(match recover(failure).clone() {
            Some(error) => Health::Failing { error },
            None => Health::Running,
        })
    }

    /// The legs the stream is received on: 1, or 2 to 4 for one started
    /// with [`ReceiveSession::start_redundant`].
    pub fn leg_count(&self) -> usize {
        self.failures.len()
    }

    /// Whether the stream is protected now: two or more legs bring it,
    /// agreeing, within the receiver class's bound (judged every 5 ms).
    /// Always false on one leg.
    pub fn protected(&self) -> bool {
        self.legs
            .as_ref()
            .is_some_and(|legs| legs.protected.load(Ordering::Relaxed))
    }

    /// What came on leg `leg` of a stream on two or more legs (see
    /// [`LegCounts`]), read without a lock; `None` on one leg, or for a
    /// leg the session does not have.
    pub fn leg_counts(&self, leg: usize) -> Option<LegCounts> {
        self.leg_counts_reader(leg).map(|reader| reader.read())
    }

    /// A reader of [`ReceiveSession::leg_counts`] to keep on another
    /// thread.
    pub fn leg_counts_reader(&self, leg: usize) -> Option<LegCountsReader> {
        let legs = self.legs.as_ref()?;
        (leg < legs.counts.len()).then(|| LegCountsReader::new(legs.counts.clone(), leg))
    }

    /// How leg `leg` of a stream on two or more legs was doing at the
    /// last look (every 5 ms); `None` on one leg.
    pub fn leg_state(&self, leg: usize) -> Option<LegState> {
        let states = &self.legs.as_ref()?.states;
        Some(byte_state(states.get(leg)?.load(Ordering::Relaxed)))
    }

    /// Whose packets come on leg `leg` of a stream on two or more legs, at
    /// the last look (every 5 ms): the address the stream comes from, and
    /// another sender's that is refused, if there is one. `None` on one leg.
    pub fn leg_senders(&self, leg: usize) -> Option<LegSender> {
        let legs = self.legs.as_ref()?;
        (leg < legs.states.len()).then(|| LegSender::from_words(legs.senders[leg].read()))
    }

    /// Names `address` as one the stream comes from, on two or more legs: for
    /// a program that knows from an announcement which device is the right
    /// one ([`ReceiveEvent::StrangerRefused`],
    /// [`ReceiveEvent::OnlyStrangers`]). What it brings is taken like any
    /// restart of the stream; and if it brings another stream than the one
    /// played for 50 packets, it is played instead, and the one before is a
    /// stranger's. Nobody else is let in by it, and it may be named before it
    /// is heard. One address for a leg: the last one named. One named for another
    /// leg stands: to correct a wrong name, name the right address for every
    /// leg. An address no longer named for any leg is a stranger's from then on,
    /// unless it is the one played: it plays until the one now named brings the
    /// stream.
    ///
    /// False, and nothing changed, on one leg, for a leg the session does not
    /// have, and for a leg that takes packets from a list of sources only
    /// ([`Leg::sources`]): start a session with other sources then.
    pub fn follow_sender(&self, leg: usize, address: Ipv4Addr) -> bool {
        let Some(legs) = &self.legs else {
            return false;
        };
        if leg >= legs.states.len() || legs.filtered[leg].load(Ordering::Relaxed) {
            return false;
        }
        let asked = ASKED | u64::from(address.to_bits());
        legs.follow[leg].store(asked, Ordering::Relaxed);
        true
    }

    /// Leg `leg`'s earliest and latest packets since last asked, in
    /// frames (as [`ReceiveSession::take_transit`] for the stream played,
    /// but over every copy that came on the leg, played or not): on two
    /// or more legs, with a clock to judge transits by.
    pub fn take_leg_transit(&self, leg: usize) -> Option<(i32, i32)> {
        let range = self.legs.as_ref()?.transit.get(leg)?;
        unpack_transit(range.swap(NO_TRANSIT, Ordering::Relaxed))
    }

    /// Packets left out on leg `leg` for their source (see
    /// [`ReceiveSession::foreign_packets`], their sum over the legs).
    pub fn leg_foreign_packets(&self, leg: usize) -> u64 {
        match &self.legs {
            Some(_) => self.leg_counts(leg).map_or(0, |c| c.foreign),
            None if leg == 0 => self.foreign_packets(),
            None => 0,
        }
    }

    /// [`ReceiveSession::source_warning`] for leg `leg` alone.
    pub fn leg_source_warning(&self, leg: usize) -> Option<String> {
        recover(self.source_warnings.get(leg)?).clone()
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
    /// one [`ReceiveSession::start_from`] was given, or than the sources a
    /// source filter allows; 0 for a session that takes any source. On
    /// two or more legs, every leg's.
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
    /// On two or more legs, each leg's that has one, named (see
    /// [`ReceiveSession::leg_source_warning`]).
    pub fn source_warning(&self) -> Option<String> {
        if let [only] = &*self.source_warnings {
            return recover(only).clone();
        }
        let said: Vec<String> = self
            .source_warnings
            .iter()
            .enumerate()
            .filter_map(|(leg, warning)| {
                recover(warning)
                    .as_ref()
                    .map(|w| format!("leg {}: {w}", leg_name(leg)))
            })
            .collect();
        (!said.is_empty()).then(|| said.join("; "))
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
        if let Some(status) = &self.status {
            status.retire();
        }
    }
}

/// Retires an AM824 stream's status board when dropped: held by the
/// receiving thread, so that readers learn it has ended however it ends.
struct RetireOnExit(Option<StatusReader>);

impl Drop for RetireOnExit {
    fn drop(&mut self) {
        if let Some(status) = &self.0 {
            status.retire();
        }
    }
}

impl Drop for ReceiveSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_player_allows_the_trip_and_the_packets_length() {
        assert_eq!(play_allowance_ms(48, 48_000), 6.0);
        assert_eq!(play_allowance_ms(6, 48_000), 5.125);
        assert_eq!(play_allowance_ms(192, 48_000), 9.0);
        assert_eq!(play_allowance_ms(96, 96_000), 6.0);
    }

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
        let sdp = anyway_stream_proto::sdp::Sdp::parse(&text).unwrap();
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

    /// What the receiving thread does for each packet on two legs (the
    /// merge, the leg's transit, sources and counts) and each look at the
    /// legs allocates nothing, a leg's silence and return included (its
    /// events aside, which are said once).
    #[test]
    fn the_work_for_each_packet_on_two_legs_allocates_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        let stream = wide_stream(2);
        let legs = 2;
        let mut merging = Merging {
            merger: Merger::new(MergeConfig {
                legs,
                class: ReceiverClass::A,
                hbr: false,
                sample_rate: 48_000,
                payload_type: 97,
                encoding: anyway_stream_proto::pcm::Encoding::L24,
                channels: 2,
                packet_frames: 48,
                ring_frames: 32_768,
                on_disagreement: Disagreement::FirstWins,
            }),
            watch: LegWatch::new(legs, ReceiverClass::A.pd_bound_ns(false)),
            shared: Arc::new(Legs {
                counts: (0..legs)
                    .map(|_| Snapshot::new(LegCounts::default().words()))
                    .collect::<Vec<_>>()
                    .into(),
                transit: (0..legs).map(|_| AtomicU64::new(NO_TRANSIT)).collect(),
                states: (0..legs).map(|_| AtomicU8::new(0)).collect(),
                protected: AtomicBool::new(false),
                senders: (0..MAX_LEGS)
                    .map(|_| Snapshot::new([0; LEG_SENDER_WORDS]))
                    .collect(),
                follow: (0..MAX_LEGS).map(|_| AtomicU64::new(0)).collect(),
                filtered: (0..MAX_LEGS).map(|_| AtomicBool::new(false)).collect(),
            }),
            whose: LegSenders::new(Ipv4Addr::UNSPECIFIED, []),
            foreign: [0; MAX_LEGS],
            senders: [None; MAX_LEGS],
            next: 0,
            rest_until: [i64::MIN; MAX_LEGS],
            all_away_since: None,
            last_look: i64::MIN,
            allowance: AllowanceCheck::new(20.0, 48_000),
            times: LegTimes::new(48_000, 10_000_000),
            playing_ssrc: None,
        };
        let mut reanchoring = Reanchoring::new(&stream, SourceKind::Fixed, 480);
        let events = Mutex::new(EventLog::default());
        // Room for the events said once, made before counting.
        recover(&events).events.reserve(EVENTS_KEPT + 1);
        let sources = [
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2))),
        ];
        let packets: Vec<Vec<u8>> = (0..4000u16).map(|i| packet(7, i)).collect();
        const MS: i64 = 1_000_000;
        let mut clocks = Clocks {
            recovering: Some(StreamClock::new(48_000, false)),
            spare: None,
        };
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        for (i, p) in packets.iter().enumerate() {
            let at = i as i64 * MS;
            // Leg 0 is cut from 1 s to 2 s; leg 1 runs 2 ms behind.
            if !(1000..2000).contains(&i) {
                merging.offer(
                    0,
                    p,
                    at,
                    Some(i as u32 * 48 + 96),
                    sources[0],
                    Some(&mut reanchoring),
                );
                let given = merging.heard(0, p, at, &clocks, Some(false));
                assert_eq!(given, at, "{i}");
                clocks.heard(given, i as u32 * 48, Heard::default());
            }
            merging.offer(
                1,
                p,
                at + 2 * MS,
                Some(i as u32 * 48 + 192),
                sources[1],
                Some(&mut reanchoring),
            );
            // Leg 1's difference is taken off once leg 0 is known to be lost.
            if (1000..2000).contains(&i) {
                let given = merging.heard(1, p, at + 2 * MS, &clocks, Some(false));
                clocks.heard(given, i as u32 * 48, Heard::default());
                assert_eq!(given, if i > 1197 { at } else { at + 2 * MS }, "{i}");
            } else {
                merging.heard(1, p, at + 2 * MS, &clocks, None);
            }
            merging.look(at + 2 * MS, &events);
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0, "allocated");
        assert_eq!(merging.merger.counts().lost, 0);
        assert!(matches!(
            recover(&events).events.front(),
            Some(ReceiveEvent::LegSilent { leg: 0 })
        ));
        assert_eq!(
            LegCounts::from_words(merging.shared.counts[0].read()).silent,
            1000
        );
        let transit = unpack_transit(merging.shared.transit[1].swap(NO_TRANSIT, Ordering::Relaxed));
        assert_eq!(transit, Some((192, 192)));
        assert!(reanchoring.vouched(sources[0].unwrap()).is_ok());
        assert!(reanchoring.vouched(sources[1].unwrap()).is_ok());
    }

    #[test]
    fn a_transit_by_ptp_is_read_to_the_nanosecond_across_a_wrap() {
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 0xffff_ff00,
        };
        // Frame f begins at f / 48 kHz; a packet stamped for frame f
        // arriving 1.25 ms after it began has that transit, wrap or not.
        for frame in [10_000i64, 89_478_485 * 48, (1i64 << 32) + 5] {
            let stamped = media.timestamp(frame);
            let arrival = media.ptp_ns(frame) + 1_250_000;
            assert_eq!(transit_ns(&media, arrival, stamped), 1_250_000);
            // Early (a sender clock ahead): negative.
            assert_eq!(
                transit_ns(&media, media.ptp_ns(frame) - 30_000, stamped),
                -30_000
            );
        }
    }

    #[test]
    fn a_sync_failure_keeps_the_clock_that_followed_the_stream_and_other_retimes_start_again() {
        let fed = || {
            let mut clock = StreamClock::new(48_000, false);
            for k in 0..20_000i64 {
                clock.packet(k * 1_000_000, (k * 48) as u32);
            }
            assert!(clock.settled());
            clock
        };
        let mut clocks = Clocks {
            recovering: None,
            spare: Some(fed()),
        };
        clocks.retime(true, true, 48_000, false);
        assert!(clocks.spare.is_none());
        assert!(clocks.recovering.as_ref().is_some_and(StreamClock::settled));
        // Back to PTP: kept following beside it.
        clocks.retime(false, false, 48_000, false);
        assert!(clocks.recovering.is_none());
        assert!(clocks.spare.as_ref().is_some_and(StreamClock::settled));
        // For a media clock of the sender's own: started again.
        clocks.retime(true, false, 48_000, false);
        assert!(clocks.recovering.as_ref().is_some_and(|c| !c.settled()));
    }

    #[test]
    fn the_sync_failure_reason_reads_as_the_status_line_says_it() {
        assert_eq!(
            Why::SyncFailure { ppm: 50.04 }.to_string(),
            "its clock drifted +50.0 ppm from this network's PTP: sync failure"
        );
        assert_eq!(
            ReceiveOptions::default().on_sync_failure,
            OnSyncFailure::Retime
        );
    }

    /// The work for each packet while timed by PTP that the sync watch
    /// adds (the stream's own clock followed beside it, the transit by
    /// PTP, the PTP state read and the watch fed) allocates nothing,
    /// through a failure found.
    #[test]
    fn watching_the_sync_of_each_packet_allocates_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 12_345,
        };
        // PTP runs 100 ppm fast of the sender's clock, which is local time.
        let model = ClockModel {
            local_ref: 0,
            ptp_ref: 0,
            drift: 100e-6,
        };
        let mut spare = StreamClock::new(48_000, false);
        let mut sync = SyncWatch::new();
        let mut state = None;
        let mut found = None;
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        for k in 0..130_000i64 {
            let arrival = k * 1_000_000 + 500_000;
            let timestamp = media.timestamp(k * 48);
            spare.packet(arrival, timestamp);
            state = sync_state(None, true, state);
            let transit = Some(transit_ns(&media, model.ptp_ns(arrival), timestamp));
            if let Some(ppm) = state.and_then(|s| sync.packet(arrival, transit, s)) {
                found = Some(ppm);
            }
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0, "allocated");
        let ppm = found.expect("found");
        assert!((ppm + 100.0).abs() < 2.0, "{ppm}");
        assert!(spare.settled());
    }

    /// With no interface named there is none to hold a stream to: refused,
    /// a group as well as an address.
    #[test]
    fn a_stream_is_not_held_to_no_interface_in_particular() {
        for to in [Ipv4Addr::new(239, 255, 83, 90), Ipv4Addr::LOCALHOST] {
            let mut stream = wide_stream(2);
            stream.destination = to;
            let refused = ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::UNSPECIFIED, &stream).by_its_interface_only(),
                ReceiveClock::Ptp(None),
                ReceiveOptions::default(),
                StreamDescription::of(&stream),
            )
            .err()
            .expect("refused");
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
            assert!(refused.to_string().contains("0.0.0.0"), "{refused}");
        }
    }

    /// Legs are read in turn, and a leg resting after a failed read is
    /// not waited on while the others are read.
    #[test]
    fn legs_are_read_in_turn_and_a_resting_leg_is_passed_over() {
        let open = || {
            let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            LegSocket {
                membership: Membership::joined(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST),
                socket,
                allowed: Vec::new(),
                sent_to: None,
                held: None,
                ssm: false,
                away_since: None,
                failing: false,
                join_failing: false,
            }
        };
        let legs = [open(), open()];
        let to = |leg: usize| legs[leg].socket.local_addr().unwrap();
        let sender = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut merging = Merging {
            merger: Merger::new(MergeConfig {
                legs: 2,
                class: ReceiverClass::A,
                hbr: false,
                sample_rate: 48_000,
                payload_type: 97,
                encoding: anyway_stream_proto::pcm::Encoding::L24,
                channels: 2,
                packet_frames: 48,
                ring_frames: 32_768,
                on_disagreement: Disagreement::FirstWins,
            }),
            watch: LegWatch::new(2, ReceiverClass::A.pd_bound_ns(false)),
            shared: Arc::new(Legs {
                counts: (0..2)
                    .map(|_| Snapshot::new(LegCounts::default().words()))
                    .collect::<Vec<_>>()
                    .into(),
                transit: (0..2).map(|_| AtomicU64::new(NO_TRANSIT)).collect(),
                states: (0..2).map(|_| AtomicU8::new(0)).collect(),
                protected: AtomicBool::new(false),
                senders: (0..MAX_LEGS)
                    .map(|_| Snapshot::new([0; LEG_SENDER_WORDS]))
                    .collect(),
                follow: (0..MAX_LEGS).map(|_| AtomicU64::new(0)).collect(),
                filtered: (0..MAX_LEGS).map(|_| AtomicBool::new(false)).collect(),
            }),
            whose: LegSenders::new(Ipv4Addr::UNSPECIFIED, []),
            foreign: [0; MAX_LEGS],
            senders: [None; MAX_LEGS],
            next: 0,
            rest_until: [i64::MIN; MAX_LEGS],
            all_away_since: None,
            last_look: i64::MIN,
            allowance: AllowanceCheck::new(20.0, 48_000),
            times: LegTimes::new(48_000, 10_000_000),
            playing_ssrc: None,
        };
        let mut buf = [0u8; 16];
        // Both have a datagram: each is read in turn.
        for leg in [0, 1, 0, 1] {
            sender.send_to(&[leg as u8], to(leg)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        let now = net::local_now_ns();
        let order: Vec<_> = (0..4)
            .map(|_| merging.read(&legs, &mut buf, now).0)
            .collect();
        assert_eq!(order, [Some(0), Some(1), Some(0), Some(1)]);
        // Leg 0 rests: its datagram waits, leg 1's is read.
        merging.rest(0, now);
        sender.send_to(&[0], to(0)).unwrap();
        sender.send_to(&[1], to(1)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(merging.read(&legs, &mut buf, now).0, Some(1));
        let (from, result) = merging.read(&legs, &mut buf, now);
        assert_eq!(from, None);
        assert!(net::is_timeout(&result.unwrap_err()));
        // Rested: read again.
        assert_eq!(merging.read(&legs, &mut buf, now + REST_NS).0, Some(0));
    }

    /// RFC 7104 section 4.1: one stream sent twice to one group, from two
    /// sources, each media section naming its own in its source filter.
    pub(crate) fn one_group_two_sources_sdp(sources: [Ipv4Addr; 2]) -> String {
        let section = |mid: &str, source: Ipv4Addr| {
            format!(
                "m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.252.40/0\r\n\
                 a=source-filter: incl IN IP4 239.69.252.40 {source}\r\n\
                 a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:direct=0\r\n\
                 a=ts-refclk:local\r\na=mid:{mid}\r\n"
            )
        };
        format!(
            "v=0\r\no=- 7104 1 IN IP4 {}\r\ns=Two sources\r\nt=0 0\r\n\
             a=group:DUP A B\r\n{}{}",
            sources[0],
            section("A", sources[0]),
            section("B", sources[1])
        )
    }

    /// The allowance check: off while timed from packets, measured
    /// afresh once timed by PTP again, and its need said once.
    #[test]
    fn the_allowance_is_judged_again_once_timed_by_ptp_again() {
        const MS: i64 = 1_000_000;
        // Class A's 20 ms at 48 kHz; both legs 30 ms late (1440 frames).
        let mut check = AllowanceCheck::new(20.0, 48_000);
        let late = 1440;
        // Timed from its packets from the start: nothing is measured.
        check.timed_by_ptp(false);
        for t in 0..400 {
            check.note((t % 2) as usize, late, t * MS);
            assert_eq!(check.judge(t * MS), None);
        }
        // Retimed to PTP: measured, and the need said after 200 ms.
        check.timed_by_ptp(true);
        let mut said = Vec::new();
        for t in 400..800 {
            check.note(t as usize % 2, late, t * MS);
            said.extend(check.judge(t * MS));
        }
        assert_eq!(
            said,
            [ReceiveEvent::NetworkAllowanceCapped {
                needed_ns: 35 * MS,
                allowance_ns: 20 * MS
            }]
        );
        // Retimed away mid-measure and back: measured afresh, but the
        // need is said once in the session.
        let mut fresh = AllowanceCheck::new(20.0, 48_000);
        for t in 0..100 {
            fresh.note(t as usize % 2, late, t * MS);
        }
        fresh.timed_by_ptp(false);
        assert_eq!(fresh.judge(400 * MS), None);
        fresh.timed_by_ptp(true);
        let mut said = Vec::new();
        for t in 500..1000 {
            fresh.note(t as usize % 2, late, t * MS);
            said.extend(fresh.judge(t * MS));
        }
        assert_eq!(said.len(), 1, "{said:?}");
        // Within the allowance (10 ms late, 15 ms with the spare):
        // nothing said.
        let mut within = AllowanceCheck::new(20.0, 48_000);
        for t in 0..400 {
            within.note((t % 2) as usize, 480, t * MS);
            assert_eq!(within.judge(t * MS), None);
        }
        assert!(within.judged);
        check.timed_by_ptp(false);
        check.timed_by_ptp(true);
        for t in 1000..1400 {
            check.note(t as usize % 2, late, t * MS);
            assert_eq!(check.judge(t * MS), None);
        }
    }

    #[test]
    fn each_leg_takes_the_sources_of_its_own_section() {
        let (s1, s2) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
        let sdp =
            anyway_stream_proto::sdp::Sdp::parse(&one_group_two_sources_sdp([s1, s2])).unwrap();
        // The proto reader joins every section's filter for the group.
        let group = Ipv4Addr::new(239, 69, 252, 40);
        assert_eq!(sdp.include_sources(group), Some(vec![s1, s2]));
        let dup = sdp.duplicates().remove(0).expect("a DUP group");
        let legs: Vec<Leg> = dup
            .streams()
            .iter()
            .map(|stream| Leg::from_sdp(Ipv4Addr::LOCALHOST, &sdp, stream))
            .collect();
        assert_eq!(legs[0].sources, [s1]);
        assert_eq!(legs[1].sources, [s2]);
        assert_eq!(
            (legs[0].mid.as_deref(), legs[1].mid.as_deref()),
            (Some("A"), Some("B"))
        );
        assert!(legs.iter().all(|l| l.join));
        // And read again by the section's mid, not by the group.
        for (leg, source) in [("A", s1), ("B", s2)] {
            let media = leg_section(&sdp, Some(leg), group).unwrap();
            assert_eq!(section_sources(&sdp, media, group), Some(vec![source]));
        }
        // Without a mid, two sections to the group are not told apart.
        assert!(leg_section(&sdp, None, group).is_none());
    }

    #[test]
    fn a_transit_range_is_kept_packed_and_taken_whole() {
        let range = AtomicU64::new(NO_TRANSIT);
        assert_eq!(unpack_transit(range.load(Ordering::Relaxed)), None);
        for transit in [5, -3, 12, 0] {
            note_transit(&range, transit);
        }
        assert_eq!(
            unpack_transit(range.swap(NO_TRANSIT, Ordering::Relaxed)),
            Some((-3, 12))
        );
        note_transit(&range, i32::MIN);
        note_transit(&range, i32::MAX);
        assert_eq!(
            unpack_transit(range.load(Ordering::Relaxed)),
            Some((i32::MIN, i32::MAX))
        );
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
