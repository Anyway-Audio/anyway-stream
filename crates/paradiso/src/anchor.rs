// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a received stream's timestamps are read against, and what to do
//! when they stop making sense.
//!
//! A stream timed by PTP is played by turning the PTP time into the
//! stream's RTP timestamps with its media clock offset (`mediaclk:direct=`
//! in its description). That offset is the sender's: a sender that
//! restarts may come back with a new one, and every timestamp after that
//! is off by a constant, by up to half a day. The packets then arrive with
//! a transit (arrival less timestamp) that no network gives, while PTP is
//! locked, and a playout reading them with the old offset reads where
//! nothing is held: silence, for as long as the receiver runs.
//!
//! [`MediaAnchor`] is the offset in use, shared without a lock with the
//! threads that play the stream, with whether its timestamps may be
//! played at all and a count of re-anchors. [`TransitWatch`] decides, from
//! each packet's transit, when the timestamps have become impossible and
//! when they agree again. [`compare`] says what of a fresh description can
//! be taken while the stream plays. The receiving session
//! ([`crate::receive_session::ReceiveSession`]) puts them together: it
//! holds playback (silence, counted as
//! [`crate::delivery::SilenceCause::AwaitingDescription`]) while the
//! timestamps are impossible, reads the stream's description again from
//! where it came from (see [`crate::redescribe`]), and re-anchors on what
//! it finds.

use std::fmt;
use std::sync::Arc;

use paradiso_proto::ptp::ClockIdentity;
use paradiso_proto::sdp::{RefClock, StreamInfo};

use crate::ring::Snapshot;

/// A transit (arrival less timestamp) further from zero than this, either
/// way, is no network's: the stream's timestamps do not agree with the
/// offset they are read with. The furthest a playout can read from the
/// clock is half a second (the ring holds twice the 250 ms ceiling of the
/// link offset), the latest packets measured anywhere were Wi-Fi stalls of
/// 300 to 640 ms (and a stream over Wi-Fi is timed from its own packets,
/// which this does not judge), and senders that stamp audio with the time
/// it was captured run tens of milliseconds behind. So 1 s is beyond
/// anything real, and anything beyond it can never be played anyway.
pub const IMPOSSIBLE_TRANSIT_NS: i64 = 1_000_000_000;

/// How long, in arrival time on this machine's clock, every packet's
/// transit has to be on one side of [`IMPOSSIBLE_TRANSIT_NS`] before the
/// timestamps are judged impossible, or possible again. A backlog read at
/// once after a stall arrives within a few milliseconds (it is stamped
/// when read), so it is never enough on its own; a PTP clock that steps
/// starts the wait again (see [`TransitWatch::packet`]).
pub const PERSIST_NS: i64 = 1_000_000_000;

/// The fewest packets over [`PERSIST_NS`] for a judgement: at the longest
/// AES67 packet time (4 ms) a second holds 250, so this only guards against
/// a judgement from a few strays.
pub const PERSIST_PACKETS: u32 = 32;

/// What a [`MediaAnchor`] says now.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    /// The media clock offset to read the stream's timestamps with.
    pub offset: u32,
    /// Whether the timestamps may be played. While false, a playout plays
    /// silence and does not read the stream (see
    /// [`crate::delivery::SilenceCause::AwaitingDescription`]).
    pub playing: bool,
    /// Times the stream was re-anchored: given a new offset, or let play
    /// again after being held. A playout jumps to its new target once each
    /// time this changes.
    pub epoch: u64,
}

/// A stream's media clock offset, shared without a lock: written by the
/// one thread that receives the stream, read by any number of others, a
/// sound card's callback included (see [`MediaAnchor::try_read`]).
#[derive(Clone)]
pub struct MediaAnchor {
    shared: Arc<Snapshot<2>>,
}

impl fmt::Debug for MediaAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MediaAnchor").field(&self.read()).finish()
    }
}

const PLAYING: u64 = 1 << 32;

impl MediaAnchor {
    /// An anchor at `offset`, playing, at epoch 0.
    pub fn new(offset: u32) -> Self {
        MediaAnchor {
            shared: Arc::new(Snapshot::new([offset as u64 | PLAYING, 0])),
        }
    }

    fn decode([word, epoch]: [u64; 2]) -> Anchor {
        Anchor {
            offset: word as u32,
            playing: word & PLAYING != 0,
            epoch,
        }
    }

    /// What it says now, waiting out a write under way: not for a
    /// real-time thread (see [`MediaAnchor::try_read`]).
    pub fn read(&self) -> Anchor {
        Self::decode(self.shared.read())
    }

    /// What it says now, or `None` if it is being written this instant:
    /// carry on with the last answer. Never waits, allocates or locks.
    pub fn try_read(&self) -> Option<Anchor> {
        self.shared.try_read().map(Self::decode)
    }

    fn write(&self, anchor: Anchor) {
        let playing = if anchor.playing { PLAYING } else { 0 };
        self.shared
            .write([anchor.offset as u64 | playing, anchor.epoch]);
    }

    /// Plays the stream at `offset` from now: a new epoch. Call from one
    /// thread only, the one that owns the stream (writes must not overlap).
    pub fn reanchor(&self, offset: u32) {
        let now = self.read();
        self.write(Anchor {
            offset,
            playing: true,
            epoch: now.epoch + 1,
        });
    }

    /// Holds playback, reading the timestamps with `offset` meanwhile:
    /// the epoch is unchanged. From one thread only, as
    /// [`MediaAnchor::reanchor`].
    pub fn hold(&self, offset: u32) {
        let now = self.read();
        self.write(Anchor {
            offset,
            playing: false,
            epoch: now.epoch,
        });
    }
}

/// What a [`TransitWatch`] has come to think.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitVerdict {
    /// Every packet's transit has been beyond [`IMPOSSIBLE_TRANSIT_NS`]
    /// for [`PERSIST_NS`]: `transit_frames` is the last one's.
    Impossible { transit_frames: i32 },
    /// They are all within it again, for as long.
    Agrees,
}

/// A run of packets on one side of the limit.
#[derive(Debug, Clone, Copy)]
struct Run {
    since_ns: i64,
    packets: u32,
}

/// Judges, packet by packet, whether a stream's timestamps can be what its
/// media clock offset says. Pure: it is given each packet's arrival time,
/// its transit when there is a clock to measure it by, and the clock's
/// generation (see [`crate::ordinary_clock::ClockStatus::generation`]).
///
/// The rule: the timestamps become impossible when every packet's
/// |transit| is over [`IMPOSSIBLE_TRANSIT_NS`] (1 s) for [`PERSIST_NS`]
/// (1 s of arrivals) and at least [`PERSIST_PACKETS`] (32) packets, and
/// possible again by the same rule the other way. A packet with no clock
/// to measure it by (PTP not locked: a relock is under way) and a change
/// of the clock's generation (its time stepped) each start the count
/// again, so neither a lock being sought nor the moment of a step is
/// judged; ordinary lateness never reaches 1 s.
#[derive(Debug, Clone)]
pub struct TransitWatch {
    limit_frames: i64,
    impossible: bool,
    run: Option<Run>,
    generation: Option<u64>,
}

impl TransitWatch {
    /// A watch for a stream of `sample_rate`, taking its timestamps to be
    /// possible.
    pub fn new(sample_rate: u32) -> Self {
        TransitWatch {
            limit_frames: IMPOSSIBLE_TRANSIT_NS * sample_rate as i64 / 1_000_000_000,
            impossible: false,
            run: None,
            generation: None,
        }
    }

    /// Whether it last judged the timestamps impossible.
    pub fn impossible(&self) -> bool {
        self.impossible
    }

    /// Takes the timestamps to be possible from now, with nothing counted:
    /// for a stream just given a new offset.
    pub fn rearm(&mut self) {
        self.impossible = false;
        self.run = None;
    }

    /// One packet, arrived at `arrival_ns` (local clock), with its transit
    /// in frames when there is a clock to measure it (`None` otherwise),
    /// and the clock's generation. Returns a verdict when it changes.
    pub fn packet(
        &mut self,
        arrival_ns: i64,
        transit_frames: Option<i32>,
        generation: u64,
    ) -> Option<TransitVerdict> {
        // HOOK (fix-sleep): a machine that has just woken (a `Resumed`
        // event from the PTP service, or the sleep detector) should start
        // the count again here as a step does, and the session should
        // re-read the description as it does on a sender restart.
        if self.generation.replace(generation) != Some(generation) {
            self.run = None;
        }
        let Some(transit) = transit_frames else {
            self.run = None;
            return None;
        };
        let beyond = (transit as i64).abs() > self.limit_frames;
        if beyond != self.impossible {
            let run = self.run.get_or_insert(Run {
                since_ns: arrival_ns,
                packets: 0,
            });
            run.packets += 1;
            if run.packets >= PERSIST_PACKETS && arrival_ns - run.since_ns >= PERSIST_NS {
                self.run = None;
                self.impossible = beyond;
                return Some(if beyond {
                    TransitVerdict::Impossible {
                        transit_frames: transit,
                    }
                } else {
                    TransitVerdict::Agrees
                });
            }
        } else {
            self.run = None;
        }
        None
    }
}

/// Why a fresh description cannot be taken while the stream plays: the
/// session ends rather than play the stream as something it is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// What of a fresh description a stream being played can take.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    /// The new media clock offset, if it differs (a description without
    /// one is offset 0, as at the start).
    pub offset: Option<(u32, u32)>,
    /// The grandmaster the stream now names, if it names another PTP
    /// clock in the same domain: the PTP service follows whichever master
    /// the network has, so this is only said.
    pub grandmaster: Option<ClockIdentity>,
}

/// Compares the description a stream is being played by with a fresh one
/// of it, field by field.
///
/// Taken while playing: the media clock offset (the point of reading it
/// again), the session's version and name, its time to live and source
/// filter (which a receiver does not use), and the grandmaster it names
/// within the same PTP domain. Refused, ending the session: the encoding,
/// sample rate, channel count, packet time and payload type (the audio
/// would be decoded as something it is not, or every packet refused), the
/// address and port (the stream is now elsewhere), and the reference
/// clock's kind or PTP domain (the clock it is timed by is gone).
pub fn compare(old: &StreamInfo, new: &StreamInfo) -> Result<Comparison, Refused> {
    let mut changed = Vec::new();
    if old.encoding != new.encoding {
        changed.push(format!(
            "encoding {} → {}",
            old.encoding.name(),
            new.encoding.name()
        ));
    }
    if old.sample_rate != new.sample_rate {
        changed.push(format!(
            "sample rate {} → {} Hz",
            old.sample_rate, new.sample_rate
        ));
    }
    if old.channels != new.channels {
        changed.push(format!("channels {} → {}", old.channels, new.channels));
    }
    if old.packet_time_us() != new.packet_time_us()
        || old.frames_per_packet != new.frames_per_packet
    {
        changed.push(format!(
            "packet time {} → {} µs",
            old.packet_time_us(),
            new.packet_time_us()
        ));
    }
    if old.payload_type != new.payload_type {
        changed.push(format!(
            "payload type {} → {}",
            old.payload_type, new.payload_type
        ));
    }
    if (old.destination, old.port) != (new.destination, new.port) {
        changed.push(format!(
            "address {}:{} → {}:{}",
            old.destination, old.port, new.destination, new.port
        ));
    }
    let mut grandmaster = None;
    match (&old.ref_clock, &new.ref_clock) {
        (
            RefClock::Ptp {
                grandmaster: was,
                domain: old_domain,
            },
            RefClock::Ptp {
                grandmaster: now,
                domain: new_domain,
            },
        ) => {
            if old_domain != new_domain {
                changed.push(format!("PTP domain {old_domain} → {new_domain}"));
            } else if was != now {
                grandmaster = Some(*now);
            }
        }
        (old_clock, new_clock) if old_clock != new_clock => {
            let words = |clock: &RefClock| match clock {
                RefClock::Unknown => "none".to_string(),
                clock => clock.to_string(),
            };
            changed.push(format!(
                "reference clock {} → {}",
                words(old_clock),
                words(new_clock)
            ));
        }
        _ => {}
    }
    if !changed.is_empty() {
        return Err(Refused(format!(
            "the stream's description changed: {}; it is not played as something it is not: \
             start receiving it again",
            changed.join(", ")
        )));
    }
    let (from, to) = (
        old.media_clock_offset.unwrap_or(0),
        new.media_clock_offset.unwrap_or(0),
    );
    Ok(Comparison {
        offset: (from != to).then_some((from, to)),
        grandmaster,
    })
}

/// How a sender's restart was told (see [`crate::receiver::ReceiveCounts`]).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartKind {
    /// It came back with a new SSRC.
    NewSsrc,
    /// Its sequence numbers and timestamps both jumped, unalike.
    NewSequence,
    /// Its timestamps jumped with its sequence numbers in order.
    TimestampJump,
    /// The receiver let go of the stream: a run of packets too old to
    /// store, or its host asked.
    Reset,
}

impl fmt::Display for RestartKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RestartKind::NewSsrc => "a new SSRC",
            RestartKind::NewSequence => "new sequence numbers and timestamps",
            RestartKind::TimestampJump => "timestamps that jumped, the sequence in order",
            RestartKind::Reset => "packets too old to store, so the receiver let go",
        })
    }
}

/// Where a stream's description can be had again.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// Its SAP announcements.
    Sap,
    /// Its device, over RTSP.
    Rtsp,
    /// Nowhere: it was given once (a file).
    Fixed,
}

/// Something a receiving session noticed about its stream, in the order it
/// happened (see [`crate::receive_session::ReceiveSession::events`]). Its
/// `Display` is a plain sentence.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum ReceiveEvent {
    /// The sender restarted, told this way.
    SenderRestarted { kind: RestartKind },
    /// Every packet's transit has been beyond 1 s for 1 s with the clock
    /// locked: the timestamps do not agree with the offset they are read
    /// with. Playback is held from here.
    TimestampsImpossible { transit_ns: i64 },
    /// The description is being read again from where it came from.
    WaitingForDescription { from: SourceKind },
    /// It cannot be read again; playback stays held until the timestamps
    /// agree with it again by themselves.
    NoFreshDescription,
    /// Read again, it says what it said: the timestamps still disagree.
    DescriptionUnchanged,
    /// Reading it again failed.
    DescriptionFailed { error: String },
    /// Its media clock offset changed.
    DescriptionChanged { from: u32, to: u32 },
    /// The offset changed, but the stream's timestamps still follow the
    /// old one: kept, to be taken if the timestamps move to it.
    ChangeNotYetFollowed { to: u32 },
    /// It names another grandmaster in the same domain.
    GrandmasterNamed { grandmaster: ClockIdentity },
    /// Playing again at this offset after `held_ns` held.
    Reanchored { offset: u32, held_ns: i64 },
    /// The timestamps agree with the offset again by themselves.
    TimestampsAgreeAgain { held_ns: i64 },
    /// The fresh description cannot be played as the stream was: the
    /// session has ended.
    DescriptionRefused { reason: String },
}

fn seconds(ns: i64) -> f64 {
    ns as f64 / 1e9
}

impl fmt::Display for ReceiveEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReceiveEvent::SenderRestarted { kind } => {
                write!(f, "The sender restarted: {kind}.")
            }
            ReceiveEvent::TimestampsImpossible { transit_ns } => write!(
                f,
                "warning: the stream's timestamps no longer agree with its description: \
                 packets arrive {:.3} s from their time with PTP locked. Playing silence \
                 instead of reading them.",
                seconds(*transit_ns)
            ),
            ReceiveEvent::WaitingForDescription { from } => match from {
                SourceKind::Sap => f.write_str(
                    "Waiting for the stream's new description: its next SAP announcement \
                     (they repeat about every 30 s; RFC 2974 allows up to 5 minutes). \
                     Silent meanwhile.",
                ),
                SourceKind::Rtsp | SourceKind::Fixed => f.write_str(
                    "Asking the stream's device for its description again. Silent meanwhile.",
                ),
            },
            ReceiveEvent::NoFreshDescription => f.write_str(
                "The stream's description was given once and cannot be read again: it is \
                 not guessed. Silent until the timestamps agree with it again; to play the \
                 stream as it is now, receive it again with its current description.",
            ),
            ReceiveEvent::DescriptionUnchanged => f.write_str(
                "The stream's description, read again, has not changed, and its timestamps \
                 still do not agree with it. Silent until they do, or the description \
                 changes.",
            ),
            ReceiveEvent::DescriptionFailed { error } => {
                write!(f, "Reading the stream's description again failed: {error}.")
            }
            ReceiveEvent::DescriptionChanged { from, to } => write!(
                f,
                "The stream's description changed: media clock offset {from} → {to}."
            ),
            ReceiveEvent::ChangeNotYetFollowed { to } => write!(
                f,
                "The stream's timestamps still follow the old offset; offset {to} is kept \
                 for when they move to it."
            ),
            ReceiveEvent::GrandmasterNamed { grandmaster } => write!(
                f,
                "The stream's description now names grandmaster {grandmaster}."
            ),
            ReceiveEvent::Reanchored { offset, held_ns } => write!(
                f,
                "Re-anchored on media clock offset {offset} after {:.1} s: playing again.",
                seconds(*held_ns)
            ),
            ReceiveEvent::TimestampsAgreeAgain { held_ns } => write!(
                f,
                "The stream's timestamps agree with its description again after {:.1} s: \
                 playing again.",
                seconds(*held_ns)
            ),
            ReceiveEvent::DescriptionRefused { reason } => write!(f, "{reason}."),
        }
    }
}

/// Least time between two requests for the description, other than the
/// one made when the timestamps become impossible: a sender that restarts
/// over and over is not asked for it over and over.
pub(crate) const REQUEST_GAP_NS: i64 = 5_000_000_000;

/// What the session's thread is to do, as [`Reanchoring`] decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// Ask for the description again.
    Request,
    /// Hold playback, reading timestamps with this offset.
    Hold(u32),
    /// Play at this offset from now, re-anchored.
    Reanchor(u32),
    /// End the session, for this reason.
    End(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Playing,
    /// Held since then. `told`: the description has been read again and
    /// was no help, so no more is asked for but on a sender restart.
    Holding {
        since_ns: i64,
        told: bool,
    },
}

/// The decisions a receiving session takes about its anchor, from packet
/// transits, sender restarts and fresh descriptions. Pure: time is given.
pub(crate) struct Reanchoring {
    watch: TransitWatch,
    state: State,
    /// The description being played by, and its offset.
    current: StreamInfo,
    /// A changed offset the timestamps did not follow yet.
    pending: Option<u32>,
    /// The newest packet's transit, as read with the current offset.
    last_transit: Option<i32>,
    source: SourceKind,
    last_request_ns: Option<i64>,
    sample_rate: u32,
}

impl Reanchoring {
    pub(crate) fn new(stream: &StreamInfo, source: SourceKind) -> Self {
        Reanchoring {
            watch: TransitWatch::new(stream.sample_rate),
            state: State::Playing,
            current: stream.clone(),
            pending: None,
            last_transit: None,
            source,
            last_request_ns: None,
            sample_rate: stream.sample_rate,
        }
    }

    fn offset(&self) -> u32 {
        self.current.media_clock_offset.unwrap_or(0)
    }

    fn frames_ns(&self, frames: i64) -> i64 {
        frames * 1_000_000_000 / self.sample_rate as i64
    }

    /// The transit the last packet would have had at `offset`.
    fn transit_at(&self, offset: u32) -> Option<i32> {
        self.last_transit
            .map(|t| (t as u32).wrapping_add(offset.wrapping_sub(self.offset())) as i32)
    }

    fn possible(&self, transit: Option<i32>) -> bool {
        transit.is_some_and(|t| self.frames_ns(t as i64).abs() <= IMPOSSIBLE_TRANSIT_NS)
    }

    fn request(&mut self, now_ns: i64, forced: bool, actions: &mut Vec<Action>) {
        if self.source == SourceKind::Fixed {
            return;
        }
        let due = self
            .last_request_ns
            .is_none_or(|at| now_ns - at >= REQUEST_GAP_NS);
        if forced || due {
            self.last_request_ns = Some(now_ns);
            actions.push(Action::Request);
        }
    }

    fn reanchor(&mut self, offset: u32, now_ns: i64, actions: &mut Vec<Action>) -> i64 {
        let held = match self.state {
            State::Holding { since_ns, .. } => now_ns - since_ns,
            State::Playing => 0,
        };
        self.state = State::Playing;
        self.pending = None;
        self.watch.rearm();
        actions.push(Action::Reanchor(offset));
        held
    }

    /// Whether playback is being held.
    pub(crate) fn holding(&self) -> bool {
        matches!(self.state, State::Holding { .. })
    }

    /// One packet: when it arrived, its transit at the current offset if
    /// there is a clock, and the clock's generation.
    pub(crate) fn packet(
        &mut self,
        now_ns: i64,
        transit_frames: Option<i32>,
        generation: u64,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        if transit_frames.is_some() {
            self.last_transit = transit_frames;
        }
        match self.watch.packet(now_ns, transit_frames, generation) {
            Some(TransitVerdict::Impossible { transit_frames }) => {
                events.push(ReceiveEvent::TimestampsImpossible {
                    transit_ns: self.frames_ns(transit_frames as i64),
                });
                // A changed offset heard earlier that fits: taken at once.
                if let Some(offset) = self.pending.filter(|o| self.possible(self.transit_at(*o))) {
                    let from = self.offset();
                    self.current.media_clock_offset = Some(offset);
                    events.push(ReceiveEvent::DescriptionChanged { from, to: offset });
                    let held_ns = self.reanchor(offset, now_ns, &mut actions);
                    events.push(ReceiveEvent::Reanchored { offset, held_ns });
                    return actions;
                }
                self.state = State::Holding {
                    since_ns: now_ns,
                    told: false,
                };
                actions.push(Action::Hold(self.offset()));
                match self.source {
                    SourceKind::Fixed => events.push(ReceiveEvent::NoFreshDescription),
                    from => {
                        events.push(ReceiveEvent::WaitingForDescription { from });
                        self.request(now_ns, true, &mut actions);
                    }
                }
            }
            Some(TransitVerdict::Agrees) => {
                let offset = self.offset();
                let held_ns = self.reanchor(offset, now_ns, &mut actions);
                events.push(ReceiveEvent::TimestampsAgreeAgain { held_ns });
            }
            None => {}
        }
        actions
    }

    /// The sender restarted.
    pub(crate) fn restarted(
        &mut self,
        now_ns: i64,
        kind: RestartKind,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        events.push(ReceiveEvent::SenderRestarted { kind });
        let mut actions = Vec::new();
        // Its description may have changed with it: looked at, at most
        // once in REQUEST_GAP_NS; while held for good reason, asked again.
        let forced = matches!(self.state, State::Holding { told: true, .. });
        if let State::Holding { since_ns, .. } = self.state {
            self.state = State::Holding {
                since_ns,
                told: false,
            };
        }
        self.request(now_ns, forced, &mut actions);
        actions
    }

    /// A description of the stream was read again (or reading it failed).
    pub(crate) fn described(
        &mut self,
        now_ns: i64,
        fresh: Result<StreamInfo, String>,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        let fresh = match fresh {
            Ok(fresh) => fresh,
            Err(error) => {
                if self.holding() {
                    events.push(ReceiveEvent::DescriptionFailed { error });
                }
                return actions;
            }
        };
        let comparison = match compare(&self.current, &fresh) {
            Ok(comparison) => comparison,
            Err(Refused(reason)) => {
                events.push(ReceiveEvent::DescriptionRefused {
                    reason: reason.clone(),
                });
                actions.push(Action::End(reason));
                return actions;
            }
        };
        if let Some(grandmaster) = comparison.grandmaster {
            events.push(ReceiveEvent::GrandmasterNamed { grandmaster });
        }
        let old = self.offset();
        let offset = comparison.offset.map(|(_, to)| to);
        // What the newest packet's transit would be at the new offset, and
        // is at the old.
        let then = offset.and_then(|to| self.transit_at(to));
        let fits = self.possible(then) || self.last_transit.is_none();
        // The rest of it (version, name) is taken as it is.
        let mut taken = fresh;
        taken.media_clock_offset = self.current.media_clock_offset;
        self.current = taken;
        match (self.state, offset) {
            (State::Holding { .. }, Some(to)) => {
                events.push(ReceiveEvent::DescriptionChanged { from: old, to });
                self.current.media_clock_offset = Some(to);
                if fits {
                    let held_ns = self.reanchor(to, now_ns, &mut actions);
                    events.push(ReceiveEvent::Reanchored {
                        offset: to,
                        held_ns,
                    });
                } else {
                    // Even the new offset does not make them possible:
                    // read with it, still held.
                    self.watch = {
                        let mut watch = TransitWatch::new(self.sample_rate);
                        watch.impossible = true;
                        watch
                    };
                    if let State::Holding { since_ns, .. } = self.state {
                        self.state = State::Holding {
                            since_ns,
                            told: true,
                        };
                    }
                    actions.push(Action::Hold(to));
                }
            }
            (State::Holding { since_ns, told }, None) => {
                if !told {
                    events.push(ReceiveEvent::DescriptionUnchanged);
                }
                self.state = State::Holding {
                    since_ns,
                    told: true,
                };
            }
            (State::Playing, Some(to)) => {
                // Taken while playing only if the timestamps already
                // follow it: nearer to a real transit than the old.
                let now = self.last_transit.map(|t| (t as i64).abs());
                let then = then.map(|t| (t as i64).abs());
                events.push(ReceiveEvent::DescriptionChanged { from: old, to });
                match (now, then) {
                    (Some(now), Some(then)) if then < now => {
                        self.current.media_clock_offset = Some(to);
                        self.reanchor(to, now_ns, &mut actions);
                        events.push(ReceiveEvent::Reanchored {
                            offset: to,
                            held_ns: 0,
                        });
                    }
                    _ => {
                        self.pending = Some(to);
                        events.push(ReceiveEvent::ChangeNotYetFollowed { to });
                    }
                }
            }
            (State::Playing, None) => {}
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso_proto::pcm::Encoding;
    use std::net::Ipv4Addr;

    const RATE: u32 = 48_000;
    const MS: i64 = 1_000_000;
    /// A transit of half a day, in frames.
    const HALF_DAY: i32 = -2_022_715_747;

    #[test]
    fn an_anchor_is_read_as_written_and_counts_its_epochs() {
        let anchor = MediaAnchor::new(1234);
        let first = anchor.try_read().unwrap();
        assert_eq!((first.offset, first.playing, first.epoch), (1234, true, 0));
        anchor.hold(99);
        assert_eq!(
            anchor.read(),
            Anchor {
                offset: 99,
                playing: false,
                epoch: 0
            }
        );
        anchor.reanchor(u32::MAX);
        assert_eq!(
            anchor.read(),
            Anchor {
                offset: u32::MAX,
                playing: true,
                epoch: 1
            }
        );
        assert_eq!(anchor.clone().read().epoch, 1);
    }

    /// Packets every millisecond from `from_ms` for `ms`, at this transit.
    fn feed(
        watch: &mut TransitWatch,
        from_ms: i64,
        ms: i64,
        transit: Option<i32>,
        gen: u64,
    ) -> Vec<(i64, TransitVerdict)> {
        (from_ms..from_ms + ms)
            .filter_map(|t| watch.packet(t * MS, transit, gen).map(|v| (t, v)))
            .collect()
    }

    #[test]
    fn timestamps_half_a_day_off_for_a_second_are_impossible_and_then_agree_again() {
        let mut watch = TransitWatch::new(RATE);
        assert!(feed(&mut watch, 0, 5_000, Some(53), 0).is_empty());
        let verdicts = feed(&mut watch, 5_000, 3_000, Some(HALF_DAY), 0);
        assert_eq!(
            verdicts,
            [(
                6_000,
                TransitVerdict::Impossible {
                    transit_frames: HALF_DAY
                }
            )]
        );
        assert!(watch.impossible());
        let verdicts = feed(&mut watch, 8_000, 3_000, Some(53), 0);
        assert_eq!(verdicts, [(9_000, TransitVerdict::Agrees)]);
    }

    #[test]
    fn ordinary_lateness_and_a_burst_read_at_once_are_not_impossible() {
        let mut watch = TransitWatch::new(RATE);
        // 900 ms late, steadily: a bad network, not a wrong offset.
        assert!(feed(&mut watch, 0, 10_000, Some(43_200), 0).is_empty());
        // 55 packets of backlog 1.37 s old, read in the same instant,
        // then the stream in time again.
        for _ in 0..55 {
            assert_eq!(watch.packet(10_000 * MS, Some(65_760), 0), None);
        }
        assert!(feed(&mut watch, 10_001, 2_000, Some(53), 0).is_empty());
        assert!(!watch.impossible());
    }

    #[test]
    fn a_relock_or_a_step_starts_the_count_again() {
        let mut watch = TransitWatch::new(RATE);
        // Impossible transits, but the clock relocks (no clock for a
        // moment) every 600 ms, and steps (a new generation) between.
        for cycle in 0..20i64 {
            let at = cycle * 600;
            assert!(feed(&mut watch, at, 300, Some(HALF_DAY), cycle as u64).is_empty());
            assert!(feed(&mut watch, at + 300, 300, None, cycle as u64).is_empty());
        }
        assert!(!watch.impossible());
        // Steady, it is judged.
        assert_eq!(feed(&mut watch, 20_000, 1_001, Some(HALF_DAY), 99).len(), 1);
    }

    #[test]
    fn a_judgement_needs_enough_packets_as_well_as_time() {
        let mut watch = TransitWatch::new(RATE);
        // 31 packets over 3 s: too few.
        for k in 0..31 {
            assert_eq!(watch.packet(k * 100 * MS, Some(HALF_DAY), 0), None);
        }
        assert!(watch
            .packet(3_100 * MS, Some(HALF_DAY), 0)
            .is_some_and(|v| matches!(v, TransitVerdict::Impossible { .. })));
    }

    fn stream(offset: u32) -> StreamInfo {
        StreamInfo {
            name: "restart".to_string(),
            origin: Ipv4Addr::new(192, 0, 2, 5),
            session_id: 7,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 1, 1),
            port: 5004,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: RATE,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::Ptp {
                grandmaster: ClockIdentity([1, 2, 3, 4, 5, 6, 7, 8]),
                domain: 0,
            },
            media_clock_offset: Some(offset),
            source: None,
        }
    }

    #[test]
    fn a_fresh_description_is_taken_field_by_field() {
        let old = stream(1000);
        let mut new = stream(5000);
        new.session_version = 9;
        new.name = "renamed".to_string();
        new.ttl = 1;
        new.ref_clock = RefClock::Ptp {
            grandmaster: ClockIdentity([9; 8]),
            domain: 0,
        };
        let taken = compare(&old, &new).unwrap();
        assert_eq!(taken.offset, Some((1000, 5000)));
        assert_eq!(taken.grandmaster, Some(ClockIdentity([9; 8])));
        assert_eq!(compare(&old, &old).unwrap().offset, None);
        // No offset in a description is offset 0, as at the start.
        let mut none = stream(0);
        none.media_clock_offset = None;
        assert_eq!(compare(&stream(0), &none).unwrap().offset, None);

        let refused = |change: fn(&mut StreamInfo)| {
            let mut new = stream(1000);
            change(&mut new);
            compare(&old, &new).unwrap_err().0
        };
        assert!(refused(|s| s.channels = 8).contains("channels 2 → 8"));
        assert!(refused(|s| s.sample_rate = 96_000).contains("sample rate 48000 → 96000 Hz"));
        assert!(refused(|s| s.encoding = Encoding::L16).contains("encoding L24 → L16"));
        assert!(refused(|s| s.frames_per_packet = 6).contains("packet time 1000 → 125 µs"));
        assert!(refused(|s| s.payload_type = 98).contains("payload type 97 → 98"));
        assert!(refused(|s| s.port = 5006).contains("address 239.69.1.1:5004 → 239.69.1.1:5006"));
        assert!(refused(|s| s.ref_clock = RefClock::Ptp {
            grandmaster: ClockIdentity([1, 2, 3, 4, 5, 6, 7, 8]),
            domain: 1
        })
        .contains("PTP domain 0 → 1"));
        assert!(refused(|s| s.ref_clock = RefClock::Local).contains("reference clock"));
        assert!(refused(|s| s.channels = 1).ends_with("start receiving it again"));
    }

    /// Runs `ms` milliseconds of packets at `transit` through `r`, from
    /// `from_ms`, gathering what it decides.
    fn run(
        r: &mut Reanchoring,
        from_ms: i64,
        ms: i64,
        transit: Option<i32>,
        gen: u64,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        (from_ms..from_ms + ms)
            .flat_map(|t| r.packet(t * MS, transit, gen, events))
            .collect()
    }

    #[test]
    fn a_restart_with_a_new_offset_holds_asks_and_reanchors_once() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap);
        let mut events = Vec::new();
        assert!(run(&mut r, 0, 2_000, Some(53), 0, &mut events).is_empty());
        // The sender restarts with a new base: with the old offset its
        // packets are half a day out.
        assert_eq!(
            r.restarted(2_000 * MS, RestartKind::NewSequence, &mut events),
            [Action::Request]
        );
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        let actions = run(
            &mut r,
            2_000,
            3_000,
            Some(HALF_DAY.wrapping_add(53)),
            0,
            &mut events,
        );
        // Asked once on the restart; on holding, asked again at once.
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        assert!(r.holding());
        // The next announcement carries the new offset: taken.
        let actions = r.described(5_000 * MS, Ok(stream(new)), &mut events);
        assert_eq!(actions, [Action::Reanchor(new)]);
        assert!(!r.holding());
        // At the new offset the transit is 53 frames again.
        assert!(run(&mut r, 5_000, 3_000, Some(53), 0, &mut events).is_empty());
        assert_eq!(
            events,
            [
                ReceiveEvent::SenderRestarted {
                    kind: RestartKind::NewSequence
                },
                ReceiveEvent::TimestampsImpossible {
                    transit_ns: (HALF_DAY.wrapping_add(53) as i64) * 1_000_000_000 / 48_000
                },
                ReceiveEvent::WaitingForDescription {
                    from: SourceKind::Sap
                },
                ReceiveEvent::DescriptionChanged {
                    from: 1000,
                    to: new
                },
                ReceiveEvent::Reanchored {
                    offset: new,
                    held_ns: 2_000 * MS
                },
            ]
        );
    }

    #[test]
    fn with_no_new_description_it_holds_and_asks_no_more() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        let actions = run(&mut r, 1_000, 2_000, Some(HALF_DAY), 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        // An announcement that says the same: said once, then nothing for
        // the next minute, however many repeats come.
        let mut later = Vec::new();
        for s in 0..60 {
            later.extend(r.described((3_000 + s * 1_000) * MS, Ok(stream(1000)), &mut events));
        }
        later.extend(run(&mut r, 63_000, 30_000, Some(HALF_DAY), 0, &mut events));
        assert!(later.is_empty(), "{later:?}");
        assert!(r.holding());
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == ReceiveEvent::DescriptionUnchanged)
                .count(),
            1
        );
        // A file cannot be read again: said, and nothing asked.
        let mut fixed = Reanchoring::new(&stream(1000), SourceKind::Fixed);
        let mut said = Vec::new();
        assert!(fixed
            .restarted(0, RestartKind::NewSsrc, &mut said)
            .is_empty());
        let actions = run(&mut fixed, 0, 5_000, Some(HALF_DAY), 0, &mut said);
        assert_eq!(actions, [Action::Hold(1000)]);
        assert_eq!(said.last(), Some(&ReceiveEvent::NoFreshDescription));
    }

    #[test]
    fn a_description_in_another_format_ends_the_session() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(HALF_DAY), 0, &mut events);
        let mut wider = stream(5000);
        wider.channels = 8;
        let actions = r.described(2_000 * MS, Ok(wider), &mut events);
        assert!(
            matches!(actions.as_slice(), [Action::End(reason)] if reason.contains("channels 2 → 8")),
            "{actions:?}"
        );
        assert!(matches!(
            events.last(),
            Some(ReceiveEvent::DescriptionRefused { .. })
        ));
    }

    #[test]
    fn relocks_and_steps_alone_ask_for_nothing() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp);
        let mut events = Vec::new();
        let mut actions = Vec::new();
        // Ten seconds of a clock that relocks and steps every 700 ms, the
        // transit sane, then impossible, in turn.
        for cycle in 0..15i64 {
            let transit = Some(if cycle % 2 == 0 { 53 } else { HALF_DAY });
            actions.extend(run(
                &mut r,
                cycle * 700,
                500,
                transit,
                cycle as u64,
                &mut events,
            ));
            actions.extend(run(
                &mut r,
                cycle * 700 + 500,
                200,
                None,
                cycle as u64,
                &mut events,
            ));
        }
        assert!(actions.is_empty(), "{actions:?}");
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn restarts_ask_at_most_once_in_five_seconds() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp);
        let mut events = Vec::new();
        let asked: usize = (0..100)
            .map(|k| {
                r.restarted(k * 100 * MS, RestartKind::TimestampJump, &mut events)
                    .len()
            })
            .sum();
        // Ten seconds of restarts every 100 ms: at 0 and at 5 s.
        assert_eq!(asked, 2);
        assert_eq!(events.len(), 100);
    }

    #[test]
    fn a_changed_offset_heard_while_playing_waits_until_the_stream_follows_it() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        // Announced before the stream restarts on it.
        let actions = r.described(1_000 * MS, Ok(stream(1000 + 480_000)), &mut events);
        assert!(actions.is_empty());
        assert_eq!(
            events.last(),
            Some(&ReceiveEvent::ChangeNotYetFollowed { to: 481_000 })
        );
        // The stream restarts on it: its packets are 10 s early by the
        // old offset, and the offset kept is taken without asking.
        let actions = run(&mut r, 1_000, 2_000, Some(53 - 480_000), 0, &mut events);
        assert_eq!(actions, [Action::Reanchor(481_000)]);
        // A stream that already follows it takes it at once.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap);
        run(&mut r, 0, 100, Some(53 - 480_000), 0, &mut events);
        let actions = r.described(1_000 * MS, Ok(stream(481_000)), &mut events);
        assert_eq!(actions, [Action::Reanchor(481_000)]);
    }

    #[test]
    fn the_events_read_as_plain_sentences() {
        assert_eq!(
            ReceiveEvent::DescriptionChanged { from: 10, to: 20 }.to_string(),
            "The stream's description changed: media clock offset 10 → 20."
        );
        assert_eq!(
            ReceiveEvent::SenderRestarted {
                kind: RestartKind::NewSsrc
            }
            .to_string(),
            "The sender restarted: a new SSRC."
        );
        assert!(ReceiveEvent::TimestampsImpossible {
            transit_ns: -42_139_911_000_000
        }
        .to_string()
        .contains("-42139.911 s"));
    }
}
