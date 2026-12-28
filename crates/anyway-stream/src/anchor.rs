// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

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
//! [`MediaAnchor`] is the offset in use, read without a lock by the
//! threads that play the stream, with whether its timestamps may be
//! played at all and a count of re-anchors; its one [`AnchorWriter`]
//! changes it. The receiving session
//! ([`crate::receive_session::ReceiveSession`]) judges each packet's
//! transit, holds playback (silence, counted as
//! [`crate::delivery::SilenceCause::AwaitingDescription`]) while the
//! timestamps are impossible, reads the stream's description again from
//! where it came from (see [`crate::redescribe`]), and re-anchors on what
//! it finds. What it noticed is told as [`ReceiveEvent`]s.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyway_stream_proto::ptp::ClockIdentity;
use anyway_stream_proto::sdp::{RefClock, StreamInfo};

use crate::media_clock::MediaClockKind;
pub use crate::merge::LegDisagreement;
use crate::receive_session::Why;
use crate::ring::Snapshot;
use crate::sleep::{SleepCursor, SleepMonitor};

/// The least |transit| (arrival less timestamp) that is no network's: the
/// stream's timestamps do not agree with the offset they are read with.
/// The limit is this, or the receiver's read-behind and this, whichever
/// is more (see [`TransitWatch::new`]): a stream read that far behind
/// plays packets that late. The latest packets measured anywhere were
/// Wi-Fi stalls of 300 to 640 ms (and a stream over Wi-Fi is timed from
/// its own packets, which this does not judge), and senders that stamp
/// audio with the time it was captured run tens of milliseconds behind;
/// so a second beyond what is read is beyond anything real, and could
/// never be played anyway.
pub(crate) const IMPOSSIBLE_TRANSIT_NS: i64 = 1_000_000_000;

/// How long, in arrival time on this machine's clock, every packet's
/// transit has to be on one side of the limit before the timestamps are
/// judged impossible, or possible again. A backlog read at once after a
/// stall arrives within a few milliseconds (it is stamped when read), so
/// it is never enough on its own; a PTP clock that steps starts the wait
/// again (see [`TransitWatch::packet`]).
pub(crate) const PERSIST_NS: i64 = 1_000_000_000;

/// The fewest packets over [`PERSIST_NS`] for a judgement: at the longest
/// AES67 packet time (4 ms) a second holds 250, so this only guards against
/// a judgement from a few strays.
pub(crate) const PERSIST_PACKETS: u32 = 32;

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
    /// The machine's sleeps, in the record the anchor watches (if it
    /// watches one: see [`AnchorWriter::watching`]), after which the
    /// stream has been checked against the clock, in [`SLEEPS_MASK`] bits.
    checked: u32,
}

const PLAYING: u64 = 1 << 32;

/// Where in the first word the count of sleeps checked starts.
const SLEEPS_SHIFT: u32 = 33;

/// The bits of a count of sleeps an anchor keeps: compared wrapping.
const SLEEPS_MASK: u32 = (1 << (64 - SLEEPS_SHIFT)) - 1;

fn decode([word, epoch]: [u64; 2]) -> Anchor {
    Anchor {
        offset: word as u32,
        playing: word & PLAYING != 0,
        epoch,
        checked: (word >> SLEEPS_SHIFT) as u32 & SLEEPS_MASK,
    }
}

/// Whether `seen` sleeps are more than `checked`, both in [`SLEEPS_MASK`]
/// bits.
fn unchecked(seen: u64, checked: u32) -> bool {
    let ahead = (seen as u32 & SLEEPS_MASK).wrapping_sub(checked) & SLEEPS_MASK;
    ahead != 0 && ahead <= SLEEPS_MASK / 2
}

/// A stream's media clock offset, read without a lock: by any number of
/// threads, a sound card's callback included (see
/// [`MediaAnchor::try_read`]). Read-only: it is changed only through the
/// one [`AnchorWriter`] it came from.
#[derive(Clone)]
pub struct MediaAnchor {
    shared: Arc<Snapshot<2>>,
    monitor: Option<&'static SleepMonitor>,
    away: Arc<AtomicBool>,
}

impl fmt::Debug for MediaAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MediaAnchor").field(&self.read()).finish()
    }
}

impl MediaAnchor {
    /// What it says now, waiting out a write under way: not for a
    /// real-time thread (see [`MediaAnchor::try_read`]).
    pub fn read(&self) -> Anchor {
        decode(self.shared.read())
    }

    /// What it says now, or `None` if it is being written this instant:
    /// carry on with the last answer. Never waits, allocates or locks.
    pub fn try_read(&self) -> Option<Anchor> {
        self.shared.try_read().map(decode)
    }

    /// Whether the machine slept after what `anchor` (read from this) was
    /// checked against: then a playout plays silence and does not read
    /// the stream (see [`crate::delivery::SilenceCause::Sleep`]) until its
    /// writer has checked the stream again. Polls the record of sleeps the
    /// anchor watches (a few clock reads and atomic operations: never
    /// waits, allocates or locks); always false for an anchor that watches
    /// none ([`AnchorWriter::new`]).
    pub fn asleep(&self, anchor: &Anchor) -> bool {
        self.monitor
            .is_some_and(|monitor| unchecked(monitor.poll(), anchor.checked))
    }

    /// Whether the network interface the stream is received on is away
    /// ([`AnchorWriter::set_away`]): then a playout plays silence and does
    /// not read the stream (see
    /// [`crate::delivery::SilenceCause::InterfaceAway`]). One atomic load.
    pub fn away(&self) -> bool {
        self.away.load(Ordering::Relaxed)
    }
}

/// The one writer of a [`MediaAnchor`]. It cannot be cloned, and it
/// writes through `&mut self`, so two writes can never overlap, which the
/// lock-free sharing needs. A receiving session keeps its own; one is made
/// here only by a host that times a stream itself (or a test).
pub struct AnchorWriter {
    shared: Arc<Snapshot<2>>,
    monitor: Option<&'static SleepMonitor>,
    away: Arc<AtomicBool>,
    /// The sleeps checked after, written with the next write.
    checked: u32,
}

impl fmt::Debug for AnchorWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AnchorWriter").field(&self.now()).finish()
    }
}

impl AnchorWriter {
    /// An anchor at `offset`, playing, at epoch 0.
    pub fn new(offset: u32) -> Self {
        AnchorWriter {
            shared: Arc::new(Snapshot::new([offset as u64 | PLAYING, 0])),
            monitor: None,
            away: Arc::new(AtomicBool::new(false)),
            checked: 0,
        }
    }

    /// As [`AnchorWriter::new`], watching the record of sleeps `sleeps`
    /// reads, from where it is: once the machine sleeps after that, its
    /// readers hold playback ([`MediaAnchor::asleep`]) until
    /// [`AnchorWriter::checked`] says the stream was checked after it.
    pub fn watching(offset: u32, sleeps: &SleepCursor) -> Self {
        let checked = sleeps.seen() as u32 & SLEEPS_MASK;
        AnchorWriter {
            shared: Arc::new(Snapshot::new([
                offset as u64 | PLAYING | (checked as u64) << SLEEPS_SHIFT,
                0,
            ])),
            monitor: Some(sleeps.monitor()),
            away: Arc::new(AtomicBool::new(false)),
            checked,
        }
    }

    /// The stream was checked against the clock after the first `sleeps`
    /// sleeps of the record watched ([`crate::sleep::SleepCursor::seen`]):
    /// said by the next [`AnchorWriter::reanchor`] or [`AnchorWriter::hold`].
    pub fn checked(&mut self, sleeps: u64) {
        self.checked = sleeps as u32 & SLEEPS_MASK;
    }

    /// Whether the network interface the stream is received on is away:
    /// its readers hold playback meanwhile ([`MediaAnchor::away`]). Takes
    /// effect at once, apart from the offset and epoch.
    pub fn set_away(&mut self, away: bool) {
        self.away.store(away, Ordering::Relaxed);
    }

    /// A read-only handle on it, for the threads that play the stream.
    pub fn reader(&self) -> MediaAnchor {
        MediaAnchor {
            shared: self.shared.clone(),
            monitor: self.monitor,
            away: self.away.clone(),
        }
    }

    fn now(&self) -> Anchor {
        decode(self.shared.read())
    }

    fn write(&mut self, anchor: Anchor) {
        let playing = if anchor.playing { PLAYING } else { 0 };
        let checked = (self.checked as u64) << SLEEPS_SHIFT;
        self.shared
            .write([anchor.offset as u64 | playing | checked, anchor.epoch]);
    }

    /// Plays the stream at `offset` from now: a new epoch.
    pub fn reanchor(&mut self, offset: u32) {
        let epoch = self.now().epoch + 1;
        self.write(Anchor {
            offset,
            playing: true,
            epoch,
            checked: self.checked,
        });
    }

    /// Holds playback, reading the timestamps with `offset` meanwhile:
    /// the epoch is unchanged.
    pub fn hold(&mut self, offset: u32) {
        let epoch = self.now().epoch;
        self.write(Anchor {
            offset,
            playing: false,
            epoch,
            checked: self.checked,
        });
    }
}

/// What a [`TransitWatch`] has come to think.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransitVerdict {
    /// Every packet's transit has been beyond the limit for
    /// [`PERSIST_NS`]: `transit_frames` is the last one's.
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
/// |transit| is over the limit (1 s, or the read-behind and 1 s) for
/// [`PERSIST_NS`] (1 s of arrivals) and at least [`PERSIST_PACKETS`] (32)
/// packets, and possible again by the same rule the other way. A packet
/// with no clock to measure it by (PTP not locked: a relock is under way)
/// and a change of the clock's generation (its time stepped) each start
/// the count again, so neither a lock being sought nor the moment of a
/// step is judged; lateness that can be played never reaches the limit.
#[derive(Debug, Clone)]
pub(crate) struct TransitWatch {
    limit_frames: i64,
    impossible: bool,
    run: Option<Run>,
    generation: Option<u64>,
}

impl TransitWatch {
    /// A watch for a stream of `sample_rate` read `read_behind_frames`
    /// behind the clock, taking its timestamps to be possible. Its limit
    /// is the larger of [`IMPOSSIBLE_TRANSIT_NS`] and the read-behind plus
    /// [`IMPOSSIBLE_TRANSIT_NS`].
    pub(crate) fn new(sample_rate: u32, read_behind_frames: u32) -> Self {
        let second = IMPOSSIBLE_TRANSIT_NS * sample_rate as i64 / 1_000_000_000;
        TransitWatch {
            limit_frames: second.max(read_behind_frames as i64 + second),
            impossible: false,
            run: None,
            generation: None,
        }
    }

    /// Whether it last judged the timestamps impossible.
    #[cfg(test)]
    pub(crate) fn impossible(&self) -> bool {
        self.impossible
    }

    fn possible(&self, transit_frames: i32) -> bool {
        (transit_frames as i64).abs() <= self.limit_frames
    }

    /// Takes the timestamps to be possible from now, with nothing counted:
    /// for a stream just given a new offset.
    pub(crate) fn rearm(&mut self) {
        self.impossible = false;
        self.run = None;
    }

    /// Takes the timestamps to be impossible from now, with nothing
    /// counted: for a stream held, read with an offset that does not fit.
    /// Starts the count of a run again, as a step does: after a sleep,
    /// packets read by the clock from before it say nothing.
    pub(crate) fn forget_run(&mut self) {
        self.run = None;
    }

    pub(crate) fn disarm(&mut self) {
        self.impossible = true;
        self.run = None;
    }

    /// One packet, arrived at `arrival_ns` (local clock), with its transit
    /// in frames when there is a clock to measure it (`None` otherwise),
    /// and the clock's generation. Returns a verdict when it changes.
    pub(crate) fn packet(
        &mut self,
        arrival_ns: i64,
        transit_frames: Option<i32>,
        generation: u64,
    ) -> Option<TransitVerdict> {
        // A sleep starts the count again too (see `forget_run`).
        if self.generation.replace(generation) != Some(generation) {
            self.run = None;
        }
        let Some(transit) = transit_frames else {
            self.run = None;
            return None;
        };
        let beyond = !self.possible(transit);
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
pub(crate) struct Refused(String);

impl Refused {
    /// The reason, as a sentence without its full stop.
    pub(crate) fn reason(&self) -> &str {
        &self.0
    }
}

/// What of a fresh description a stream being played can take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Comparison {
    /// The new media clock offset, if it differs (a description without
    /// one is offset 0, as at the start).
    pub(crate) offset: Option<(u32, u32)>,
    /// The grandmaster the stream now names, if it names another PTP
    /// clock in the same domain: the PTP service follows whichever leader
    /// the network has, so this is only said.
    pub(crate) grandmaster: Option<ClockIdentity>,
    /// The reference clock it now names, if it is of another kind than
    /// the one the stream was played by (a device just restarted may name
    /// its own clock until it locks): nothing of it is taken until it
    /// names that clock again.
    pub(crate) clock: Option<RefClock>,
}

fn clock_words(clock: &RefClock) -> String {
    match clock {
        RefClock::Unknown => "none".to_string(),
        clock => clock.to_string(),
    }
}

/// Compares the description a stream is being played by with a fresh one
/// of it, field by field.
///
/// Taken while playing: the media clock offset (the point of reading it
/// again), the session's version and name, its time to live and source
/// filter (which a receiver does not use), and the grandmaster it names
/// within the same PTP domain. Waited out: a reference clock of another
/// kind ([`Comparison::clock`]). Refused, ending the session: the
/// encoding, sample rate, channel count, packet time and payload type
/// (the audio would be decoded as something it is not, or every packet
/// refused), the address and port (the stream is now elsewhere), and
/// another PTP domain (the clock it is timed by is not the one followed).
pub(crate) fn compare(old: &StreamInfo, new: &StreamInfo) -> Result<Comparison, Refused> {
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
    let mut clock = None;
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
        (old_clock, new_clock) if old_clock != new_clock => clock = Some(new_clock.clone()),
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
        clock,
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
    SenderRestarted {
        /// How the restart was told.
        kind: RestartKind,
    },
    /// Every packet's transit has been beyond the limit for 1 s with the
    /// clock locked: the timestamps do not agree with the offset they are
    /// read with. Playback is held from here.
    TimestampsImpossible {
        /// The last packet's transit (arrival less timestamp), in nanoseconds; negative if the packet arrived before its timestamp.
        transit_ns: i64,
    },
    /// The description is being read again from where it came from.
    WaitingForDescription {
        /// Where the description is being read from.
        from: SourceKind,
    },
    /// Still held after `waited_ns`: said once a minute.
    StillWaiting {
        /// How long playback has been held, in nanoseconds.
        waited_ns: i64,
        /// Where the description is awaited from.
        from: SourceKind,
    },
    /// The description's source filter named other sources than the stream
    /// was joined for: the group was joined again for these.
    SourcesFollowed {
        /// The sender addresses the description now names, which packets are taken from.
        sources: Vec<Ipv4Addr>,
    },
    /// Held for 5 minutes (the longest RFC 2974 lets announcements be
    /// apart) with no description that fits: said once. Still held.
    GaveUpWaiting {
        /// Where the description was awaited from.
        from: SourceKind,
    },
    /// It cannot be read again; playback stays held until the timestamps
    /// agree with it again by themselves.
    NoFreshDescription,
    /// Read again, it says what it said: the timestamps still disagree.
    DescriptionUnchanged,
    /// Reading it again failed.
    DescriptionFailed {
        /// Why reading it failed, as a sentence.
        error: String,
    },
    /// Its media clock offset changed.
    DescriptionChanged {
        /// The offset the stream was played with, in RTP timestamp units.
        from: u32,
        /// The offset the new description gives, in RTP timestamp units.
        to: u32,
    },
    /// The offset changed, but the stream's timestamps still follow the
    /// old one: kept, to be taken if the timestamps move to it soon.
    ChangeNotYetFollowed {
        /// The offset the new description gives, in RTP timestamp units.
        to: u32,
    },
    /// It names another grandmaster in the same domain.
    GrandmasterNamed {
        /// The clock identity the description names.
        grandmaster: ClockIdentity,
    },
    /// It names a reference clock of another kind than the one the stream
    /// was played by: waited out.
    ClockReferenceChanged {
        /// The new reference clock, as the description writes it.
        now: String,
    },
    /// A description that changed (`what`), heard while the stream plays
    /// well and with no sender restart in the last minute: not acted on.
    /// Said at most once a minute.
    ChangeIgnored {
        /// What changed, as a short phrase.
        what: String,
    },
    /// A description with media clock offset `to` (played by: `from`),
    /// heard from the stream's sender while the stream is stopped: kept,
    /// the newest only, for at most [`STOPPED_DESCRIPTION_KEPT_NS`], and
    /// taken if the stream's packets return following it and not the
    /// offset played by.
    DescriptionKeptWhileStopped {
        /// The offset the stream was played with, in RTP timestamp units.
        from: u32,
        /// The offset of the description kept, in RTP timestamp units.
        to: u32,
    },
    /// Announcements of the session came from another address than the
    /// stream's packets (`count` of them since this was last said): not
    /// acted on. Said at most once a minute.
    AnnouncementFromElsewhere {
        /// The address the announcements came from.
        from: IpAddr,
        /// The address the stream's packets came from.
        sender: IpAddr,
        /// How many announcements came from `from` since this was last said.
        count: u64,
    },
    /// Playing again at this offset after `held_ns` held.
    Reanchored {
        /// The media clock offset now played with, in RTP timestamp units.
        offset: u32,
        /// How long playback was held, in nanoseconds.
        held_ns: i64,
    },
    /// The stream's packets returned following the description kept while
    /// it was stopped (see [`ReceiveEvent::DescriptionKeptWhileStopped`]):
    /// re-anchored on its `offset` at once, with no wait for another.
    ReanchoredOnReturn {
        /// The media clock offset now played with, in RTP timestamp units.
        offset: u32,
    },
    /// The timestamps agree with the offset again by themselves.
    TimestampsAgreeAgain {
        /// How long playback was held, in nanoseconds.
        held_ns: i64,
    },
    /// The machine slept this long: playback is held until the stream's
    /// timestamps are checked against the clock again, once it has a time
    /// again after the sleep.
    Slept {
        /// How long the machine slept, in nanoseconds.
        slept_ns: i64,
    },
    /// After the sleep, the stream's timestamps agree with the clock (the
    /// sender carried on as it was), or no packet came to check them by:
    /// playing again after `held_ns`.
    CheckedAfterSleep {
        /// How long playback was held, in nanoseconds.
        held_ns: i64,
    },
    /// The fresh description cannot be played as the stream was: the
    /// session has ended.
    DescriptionRefused {
        /// Why, as a sentence.
        reason: String,
    },
    /// The network interface the stream is received on went away (its
    /// address is no longer the machine's): playback is held until it is
    /// back (see [`crate::link`]).
    InterfaceGone,
    /// It is back, and the stream's group joined again after `away_ns`.
    InterfaceBack {
        /// How long the interface was gone, in nanoseconds.
        away_ns: i64,
    },
    /// The description, read again and taken (from the stream's sender,
    /// while its playback is held or in the minute after a sender
    /// restart), changed what it says the media clock is, from `from` to
    /// `to`, in a way that changes how the stream is timed.
    MediaClockChanged {
        /// The kind of media clock the stream was timed by.
        from: MediaClockKind,
        /// The kind it is timed by now.
        to: MediaClockKind,
    },
    /// Its media clock is now one not derived from PTP (`kind`: the
    /// sender's own, or a form not known): played from its packets'
    /// arrival from here (see [`crate::stream_clock`]), not by PTP.
    RetimedFromPackets {
        /// The media clock's kind.
        kind: MediaClockKind,
    },
    /// Its media clock is now derived from PTP again: played by the PTP
    /// clock at this media clock offset from here.
    RetimedByPtp {
        /// The media clock offset played with, in RTP timestamp units.
        offset: u32,
    },
    /// The description says the media clock is derived from PTP again,
    /// but the session cannot play it by PTP (`why`): still played from
    /// its packets' arrival.
    KeptOnArrival {
        /// Why PTP cannot be used, as a sentence.
        why: String,
    },
    /// The description gives a unicast destination that is not one of this
    /// machine's addresses (said at the start). The stream's port is bound
    /// on every address of the machine, so it is received if it is sent
    /// here all the same; a description that names its sender's address
    /// as the destination looks so.
    NotThisMachinesAddress {
        /// The destination address the description gives.
        address: Ipv4Addr,
    },
    /// A stream received on two or more legs (SMPTE ST 2022-7; see
    /// [`crate::receive_session::ReceiveSession::start_redundant`]) is no
    /// longer protected: a loss on the legs still heard would be heard.
    /// `leg` (an index into the legs given, from 0) is the leg whose
    /// state took the protection away, and `reason` what that is.
    /// Playback goes on from the other legs.
    ProtectionLost {
        /// The leg whose state took the protection away.
        leg: usize,
        /// What that state is.
        reason: ProtectionLoss,
    },
    /// It is protected again: two or more legs bring the stream within
    /// the receiver class's bound.
    ProtectionRestored,
    /// Leg `leg` has not been heard for the leg-silent time (50 ms, or 20
    /// packet times if longer) while another leg plays: nothing in
    /// playback changes.
    LegSilent {
        /// The leg, from 0.
        leg: usize,
    },
    /// Leg `leg` is heard again after `silent_ns` without packets.
    LegBack {
        /// The leg, from 0.
        leg: usize,
        /// How long it was silent, in nanoseconds.
        silent_ns: i64,
    },
    /// Leg `leg`'s packets come `behind_ns` behind where the stream was
    /// due (smoothed), more than the receiver class's bound on the path
    /// differential: it repairs only losses that its delay still fits
    /// in, and does not count as protecting the stream.
    LegTooLate {
        /// The leg, from 0.
        leg: usize,
        /// How far behind where the stream was due, smoothed, in nanoseconds.
        behind_ns: i64,
    },
    /// Leg `leg` carries what does not continue the stream leg `playing`
    /// brings, the one played (`what`), for a second: its packets are not
    /// played while another leg brings the stream. A misconfigured sender,
    /// or two senders that are not a pair. At the start the first stream
    /// heard is played, whichever leg brings it: a misconfigured leg
    /// heard first is the one played, and the leg it disagrees with is
    /// named here.
    LegsDisagree {
        /// The leg that disagrees, from 0.
        leg: usize,
        /// The leg played, from 0.
        playing: usize,
        /// How it disagrees.
        what: LegDisagreement,
    },
    /// The slower leg's transit, as measured in the first 200 ms both legs
    /// were heard, with a 5 ms spare (`needed_ns`), needs more network
    /// allowance than the session's (`allowance_ns`,
    /// [`crate::receive_session::RedundancyOptions::network_allowance_ms`]),
    /// at which it stays: the allowance is capped there so that the delay
    /// is known at the start. The slower leg's copies may then come too
    /// late to fill in for the faster leg. Said once.
    NetworkAllowanceCapped {
        /// The allowance the slower leg's transit needs, in nanoseconds.
        needed_ns: i64,
        /// The allowance kept, in nanoseconds.
        allowance_ns: i64,
    },
    /// Packets that are not the stream's come on leg `leg`, from an address
    /// that never brought it and is not named for it: another sender's, not
    /// played, however long the stream is silent. Said once, until
    /// [`ReceiveEvent::StrangerGone`]. A program that knows the address to be
    /// the stream's says so with
    /// [`crate::receive_session::ReceiveSession::follow_sender`].
    StrangerRefused {
        /// The leg, from 0.
        leg: usize,
        /// The address its packets come from.
        address: Ipv4Addr,
        /// The SSRC they carried last.
        ssrc: u32,
    },
    /// The sender told of by [`ReceiveEvent::StrangerRefused`] was not heard
    /// for ten seconds, or its address has become the stream's.
    StrangerGone {
        /// The leg, from 0.
        leg: usize,
        /// The address.
        address: Ipv4Addr,
    },
    /// The stream has been silent for a second, and all that comes is from an
    /// address that is not known to be its sender's (`address`, on leg
    /// `leg`, sends most there; others may send too): not played. It may be a
    /// stranger, or the right device, back with another address, or another path's
    /// SSRC. Said once in a silence. Starting the session again is no sure
    /// cure: it plays whoever is heard first, unless the description's origin or
    /// a source filter names who it is.
    OnlyStrangers {
        /// The leg, from 0.
        leg: usize,
        /// The address.
        address: Ipv4Addr,
        /// More than one address sends there. At most four are told apart, so
        /// the right device may be none of those named to the program.
        several: bool,
    },
    /// Copies on leg `leg` carried other bytes than the copy played under
    /// the same SSRC, sequence number and timestamp (`copies` of them so
    /// far): the first copy to arrive is played. Said at most once a
    /// minute.
    LegPayloadDiffers {
        /// The leg, from 0.
        leg: usize,
        /// Copies so far that differed.
        copies: u64,
    },
    /// The network interface of leg `leg` went away while another leg's
    /// is there: playback is not held, and the leg's missing packets are
    /// counted as its `away`. When every leg's interface is gone,
    /// [`ReceiveEvent::InterfaceGone`] follows and playback holds.
    LegInterfaceGone {
        /// The leg, from 0.
        leg: usize,
    },
    /// It is back after `away_ns`, and its group is joined again.
    LegInterfaceBack {
        /// The leg, from 0.
        leg: usize,
        /// How long its interface was away, in nanoseconds.
        away_ns: i64,
    },
    /// A synchronisation failure (AES67-2023 clause 8.2, PICS 8.2-6): the
    /// stream is timed by this network's PTP, but its sender's clock runs
    /// at another rate, `ppm` (see [`crate::sync_watch`] for the test and
    /// its thresholds). Said once until the watch starts again (the PTP
    /// time steps, relocks, loses its lock or changes grandmaster; the
    /// sender restarts; the stream is re-anchored on another offset, held,
    /// or retimed), and counted
    /// ([`crate::receive_session::ReceiveSession::sync_failures`]).
    ///
    /// `retimed`: played from its packets' arrival from here, by the
    /// stream's own clock, which has followed it all along
    /// ([`crate::receive_session::OnSyncFailure::Retime`], the default). It
    /// is played by PTP again ([`ReceiveEvent::RetimedByPtp`]) only when
    /// its sender gives a changed description, or when asked
    /// ([`crate::receive_session::ReceiveSession::return_to_ptp`]). Not
    /// retimed ([`crate::receive_session::OnSyncFailure::Report`]): still
    /// played by PTP.
    SyncFailure {
        /// The sender's clock against this network's PTP time, in parts per
        /// million: positive when it runs fast.
        ppm: f64,
        /// Whether the stream is played from its packets' arrival from here.
        retimed: bool,
    },
    /// Asked to play a stream retimed for a sync failure by PTP again
    /// ([`crate::receive_session::ReceiveSession::return_to_ptp`]), the
    /// session would not, for this reason (`why`): it is held or silent
    /// for a protected description, it has no PTP lock it trusts, or the
    /// stream's packets do not follow PTP at its offset. Still played from
    /// its own packets.
    ReturnToPtpRefused {
        /// Why, as a phrase.
        why: String,
    },
}

/// Why a stream received on two or more legs is no longer protected (see
/// [`ReceiveEvent::ProtectionLost`]).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionLoss {
    /// The leg has not been heard since the stream started.
    NeverHeard,
    /// The leg fell silent.
    Silent,
    /// The leg is later than the receiver class's bound.
    TooLate,
    /// The leg carries another stream.
    Disagrees,
}

/// A leg's name in a sentence: A for the first, B for the second.
fn leg_name(leg: usize) -> char {
    (b'A' + leg.min(25) as u8) as char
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
            ReceiveEvent::StillWaiting { waited_ns, from } => write!(
                f,
                "Still silent after {:.0} s, waiting for {}.",
                seconds(*waited_ns),
                match from {
                    SourceKind::Sap => "an announcement of the stream that fits its packets",
                    SourceKind::Rtsp => "the device to describe the stream as it now sends it",
                    SourceKind::Fixed => "the stream's timestamps to agree with its description",
                }
            ),
            ReceiveEvent::GaveUpWaiting { from } => match from {
                SourceKind::Sap => f.write_str(
                    "In 5 minutes no announcement has matched the stream this session \
                     started from: the device may have given the stream a new identity. \
                     Receive the stream again. Still silent.",
                ),
                SourceKind::Rtsp => f.write_str(
                    "In 5 minutes the device has not described the stream as it now sends \
                     it. Receive the stream again. Still silent.",
                ),
                SourceKind::Fixed => f.write_str(
                    "In 5 minutes the stream's timestamps have not agreed with its \
                     description. Receive it again with its current description. Still \
                     silent.",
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
                 for a minute, for if they move to it."
            ),
            ReceiveEvent::GrandmasterNamed { grandmaster } => write!(
                f,
                "The stream's description now names grandmaster {grandmaster}."
            ),
            ReceiveEvent::ClockReferenceChanged { now } => write!(
                f,
                "The stream's clock reference is now {now}: waiting for it to name our PTP \
                 clock again."
            ),
            ReceiveEvent::ChangeIgnored { what } => write!(
                f,
                "A description of the stream with {what} was heard while it plays well, \
                 with no sender restart: ignored."
            ),
            ReceiveEvent::DescriptionKeptWhileStopped { from, to } => write!(
                f,
                "A description of the stream with media clock offset {from} → {to} was heard \
                 while the stream is stopped: kept for {} s, for if its packets return \
                 following it.",
                STOPPED_DESCRIPTION_KEPT_NS / 1_000_000_000
            ),
            ReceiveEvent::AnnouncementFromElsewhere {
                from,
                sender,
                count,
            } => write!(
                f,
                "{count} announcement{} of the stream came from {from}, not from its sender \
                 {sender}: ignored.",
                if *count == 1 { "" } else { "s" }
            ),
            ReceiveEvent::Reanchored { offset, held_ns } => write!(
                f,
                "Re-anchored on media clock offset {offset} after {:.1} s: playing again.",
                seconds(*held_ns)
            ),
            ReceiveEvent::ReanchoredOnReturn { offset } => write!(
                f,
                "The stream returned following the description heard while it was stopped: \
                 re-anchored on media clock offset {offset} at once."
            ),
            ReceiveEvent::TimestampsAgreeAgain { held_ns } => write!(
                f,
                "The stream's timestamps agree with its description again after {:.1} s: \
                 playing again.",
                seconds(*held_ns)
            ),
            ReceiveEvent::DescriptionRefused { reason } => write!(f, "{reason}."),
            ReceiveEvent::Slept { slept_ns } => write!(
                f,
                "The machine slept for {:.1} s: playback held until the stream's timestamps \
                 are checked against the clock again.",
                seconds(*slept_ns)
            ),
            ReceiveEvent::CheckedAfterSleep { held_ns } => write!(
                f,
                "After the sleep the stream's timestamps agree with the clock: playing again \
                 after {:.1} s.",
                seconds(*held_ns)
            ),
            ReceiveEvent::InterfaceGone => f.write_str(
                "The network interface went away: playback held until it is back and the \
                 stream's group is joined again.",
            ),
            ReceiveEvent::SourcesFollowed { sources } => {
                let list: Vec<String> = sources.iter().map(Ipv4Addr::to_string).collect();
                write!(
                    f,
                    "The description's source filter changed: the group is now joined for {}.",
                    list.join(", ")
                )
            }
            ReceiveEvent::InterfaceBack { away_ns } => write!(
                f,
                "The network interface is back after {:.1} s: the stream's group is joined \
                 again.",
                seconds(*away_ns)
            ),
            ReceiveEvent::MediaClockChanged { from, to } => write!(
                f,
                "The stream's description changed its media clock: {from} → {to}."
            ),
            ReceiveEvent::RetimedFromPackets { kind } => write!(
                f,
                "Its description says mediaclk:{kind}, a media clock not derived from PTP: \
                 played from its packets' arrival from here."
            ),
            ReceiveEvent::RetimedByPtp { offset } => write!(
                f,
                "Its media clock is derived from PTP again: played by PTP at media clock \
                 offset {offset} from here."
            ),
            ReceiveEvent::ReturnToPtpRefused { why } => write!(
                f,
                "Not played by PTP again as asked: {why}. Still played from its own packets."
            ),
            ReceiveEvent::SyncFailure { ppm, retimed } => write!(
                f,
                "Sync failure: the sender's clock runs {ppm:+.1} ppm from this network's PTP \
                 time{}",
                if *retimed {
                    "; played from its own packets from here, until its description changes"
                } else {
                    "; still played by PTP, as asked"
                }
            ),
            ReceiveEvent::NotThisMachinesAddress { address } => write!(
                f,
                "warning: the description says the stream is sent to {address}, which is not \
                 an address of this machine; listening on its port on every address of this \
                 machine all the same."
            ),
            ReceiveEvent::KeptOnArrival { why } => write!(
                f,
                "The description says the media clock is derived from PTP again, but {why}: \
                 still played from the packets' arrival. Receive the stream again to play it \
                 by PTP."
            ),
            ReceiveEvent::ProtectionLost { leg, reason } => {
                let leg = leg_name(*leg);
                match reason {
                    ProtectionLoss::NeverHeard => write!(
                        f,
                        "warning: not protected: leg {leg} has not been heard since the stream \
                         started. Playing from the other leg."
                    ),
                    ProtectionLoss::Silent => write!(
                        f,
                        "warning: not protected: leg {leg} is silent. Playing from the other leg."
                    ),
                    ProtectionLoss::TooLate => write!(
                        f,
                        "warning: not protected: leg {leg} is later than the receiver class \
                         allows. Playing from the other leg."
                    ),
                    ProtectionLoss::Disagrees => write!(
                        f,
                        "warning: not protected: leg {leg} carries another stream. Playing from \
                         the other leg."
                    ),
                }
            }
            ReceiveEvent::ProtectionRestored => {
                f.write_str("Protected again: two legs bring the stream.")
            }
            ReceiveEvent::LegSilent { leg } => {
                write!(f, "Leg {} is silent; the other leg plays.", leg_name(*leg))
            }
            ReceiveEvent::LegBack { leg, silent_ns } => write!(
                f,
                "Leg {} is heard again after {:.1} s.",
                leg_name(*leg),
                seconds(*silent_ns)
            ),
            ReceiveEvent::LegTooLate { leg, behind_ns } => write!(
                f,
                "warning: leg {}'s packets come {:.1} ms behind the stream, more than the \
                 receiver class allows: it repairs only short losses.",
                leg_name(*leg),
                *behind_ns as f64 / 1e6
            ),
            ReceiveEvent::LegsDisagree { leg, playing, what } => write!(
                f,
                "warning: leg {} carries {what} than leg {}, which is played: it is not \
                 played while leg {} brings the stream.",
                leg_name(*leg),
                leg_name(*playing),
                leg_name(*playing)
            ),
            ReceiveEvent::NetworkAllowanceCapped {
                needed_ns,
                allowance_ns,
            } => write!(
                f,
                "warning: the slower leg needs {:.1} ms of network allowance; the session \
                 keeps its {:.1} ms, so that leg's copies may come too late to fill in if the \
                 faster leg fails.",
                *needed_ns as f64 / 1e6,
                *allowance_ns as f64 / 1e6
            ),
            ReceiveEvent::StrangerRefused { leg, address, .. } => write!(
                f,
                "warning: another sender, {address}, uses the address of path {}: it is not played.",
                leg_name(*leg)
            ),
            ReceiveEvent::StrangerGone { leg, address } => write!(
                f,
                "The other sender on path {}, {address}, is no longer heard as one.",
                leg_name(*leg)
            ),
            ReceiveEvent::OnlyStrangers {
                leg,
                address,
                several: true,
            } => write!(
                f,
                "warning: the stream is silent. Several devices send on path {}, {address} the \
                 most: none of their addresses is named for this stream, and none is played. If \
                 the right device is among them, pick the stream again while no other device \
                 sends there.",
                leg_name(*leg)
            ),
            ReceiveEvent::OnlyStrangers { leg, address, .. } => write!(
                f,
                "warning: the stream is silent. What comes on path {} is from another address, \
                 {address}, that is not named for this stream: it is not played. If that is the \
                 right device, pick the stream again while no other device sends there.",
                leg_name(*leg)
            ),
            ReceiveEvent::LegPayloadDiffers { leg, copies } => write!(
                f,
                "warning: {copies} cop{} on leg {} carried other audio than the copy played \
                 (the first to arrive is played).",
                if *copies == 1 { "y" } else { "ies" },
                leg_name(*leg)
            ),
            ReceiveEvent::LegInterfaceGone { leg } => write!(
                f,
                "Leg {}'s network interface went away; the other leg plays.",
                leg_name(*leg)
            ),
            ReceiveEvent::LegInterfaceBack { leg, away_ns } => write!(
                f,
                "Leg {}'s network interface is back after {:.1} s: its group is joined again.",
                leg_name(*leg),
                seconds(*away_ns)
            ),
        }
    }
}

/// Least time between two requests for the description, other than the
/// one made when the timestamps become impossible: a sender that restarts
/// over and over is not asked for it over and over.
pub(crate) const REQUEST_GAP_NS: i64 = 5_000_000_000;

/// How long after a sender's restart a description that changed is acted
/// on while the stream still plays (and how long a changed offset it did
/// not follow yet is kept). A device that restarts re-announces on its
/// usual cycle, about every 30 s, so this hears it at least once; and a
/// description from someone else can act only in the minute after a real
/// restart, and only from the sender's own address.
pub(crate) const RESTART_WINDOW_NS: i64 = 60_000_000_000;

/// How long without a packet taken a stream is taken to have stopped.
const STOPPED_NS: i64 = 1_000_000_000;

/// How long a changed description heard while the stream is stopped is
/// kept (120 s), for its packets to return following it (see
/// [`ReceiveEvent::DescriptionKeptWhileStopped`]): longer than a device
/// takes to power-cycle and announce, short enough that an old one is not
/// taken for a later return.
pub const STOPPED_DESCRIPTION_KEPT_NS: i64 = 120_000_000_000;

/// Least time between two reports of the same kind of ignored
/// announcement, and between two "still waiting" lines.
const REPORT_GAP_NS: i64 = 60_000_000_000;

/// After this long held, it is said plainly that waiting may not help:
/// RFC 2974's upper bound for the spacing of announcements.
const GIVE_UP_NS: i64 = 300_000_000_000;

/// What the session's thread is to do, as [`Reanchoring`] decides.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    /// Ask for the description again.
    Request,
    /// Hold playback, reading timestamps with this offset.
    Hold(u32),
    /// Play at this offset from now, re-anchored.
    Reanchor(u32),
    /// End the session, for this reason.
    End(String),
    /// The stream has been checked against the clock after the first this
    /// many sleeps (said with the next hold or re-anchor).
    Checked(u64),
    /// The network interface is away (true) or back (false).
    Away(bool),
    /// Time the stream another way from now, re-anchored.
    Retime(Retime),
}

/// How a stream is timed from now (see [`Action::Retime`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Retime {
    /// From its packets' arrival (the stream's own clock, recovered), at
    /// offset 0, for this reason.
    Arrival(Why),
    /// By the PTP clock, at this media clock offset.
    Ptp(u32),
}

/// Packets in a row, after a sleep and with a clock again, on one side of
/// the limit that settle whether the timestamps agree: a few, as the clock
/// is known to be new (no step or relock can be under way) and the
/// question is only whether the sender carried on as it was.
const RESUME_PACKETS: u32 = 8;

/// The longest playback is held after a sleep for packets to check: past
/// it, playing again, the packets judged as ever.
const RESUME_WAIT_NS: i64 = 10_000_000_000;

/// The check of a stream after the machine slept.
#[derive(Debug, Clone, Copy)]
struct Resume {
    /// The sleeps it is for (see [`crate::sleep::SleepCursor::seen`]).
    sleeps: u64,
    since_ns: i64,
    /// Packets in a row, with a clock, whose transit was possible, and
    /// impossible.
    possible: u32,
    impossible: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Playing,
    /// Held since then. `told`: the description has been read again and
    /// was no help, so no more is asked for but on a sender restart.
    /// `reported`: the last "still waiting" line.
    Holding {
        since_ns: i64,
        told: bool,
        reported_ns: i64,
        gave_up: bool,
    },
}

/// A report said at most once a minute, with what was not said meanwhile.
#[derive(Debug, Default)]
struct Throttled {
    last_ns: Option<i64>,
    count: u64,
}

impl Throttled {
    /// Counts one; whether to say it now, with how many it stands for.
    fn due(&mut self, now_ns: i64) -> Option<u64> {
        self.count += 1;
        if self.last_ns.is_some_and(|at| now_ns - at < REPORT_GAP_NS) {
            return None;
        }
        self.last_ns = Some(now_ns);
        Some(std::mem::take(&mut self.count))
    }
}

/// What is said when a stream's description turns protected.
fn protected_reason(said: &str, then: &str) -> String {
    format!(
        "the stream's description now says it is protected, its audio encrypted ({said}); \
         played, it would be noise, so {then}"
    )
}

/// The decisions a receiving session takes about its anchor, from packet
/// transits, sender restarts and fresh descriptions. Pure: time is given.
pub(crate) struct Reanchoring {
    watch: TransitWatch,
    state: State,
    /// The description being played by, and its offset.
    current: StreamInfo,
    /// A changed offset the timestamps did not follow yet, and until when
    /// it is kept.
    pending: Option<(u32, i64)>,
    /// A changed offset heard while the stream was stopped, and when: the
    /// newest only, taken on the first packet back with a transit if that
    /// packet is impossible at the current offset and possible at it, and
    /// dropped on that packet otherwise (see [`STOPPED_DESCRIPTION_KEPT_NS`]).
    stopped_pending: Option<(u32, i64)>,
    /// The newest packet's transit, as read with the current offset.
    last_transit: Option<i32>,
    /// Where the stream's packets come from.
    sender: Option<IpAddr>,
    /// Where each leg's copies of the stream come from, for a stream
    /// received on two or more legs (see [`Reanchoring::set_senders`]).
    senders: [Option<IpAddr>; crate::merge::MAX_LEGS],
    source: SourceKind,
    last_request_ns: Option<i64>,
    last_restart_ns: Option<i64>,
    /// Whether the clock reference has been said to have changed, since
    /// the last description that named the stream's own.
    clock_said: bool,
    /// When the newest packet was taken, and whether the description has
    /// been asked for since it was seen to have stopped.
    last_taken_ns: Option<i64>,
    stop_asked: bool,
    /// The check under way after a sleep, if one is.
    resume: Option<Resume>,
    ignored: Throttled,
    elsewhere: Throttled,
    /// Since when the stream is silent because its description turned
    /// protected ([`Reanchoring::described_protected`]).
    protected_since_ns: Option<i64>,
    sample_rate: u32,
    /// What the description played by says the media clock is.
    kind: MediaClockKind,
    /// Whether the stream is played from its packets' arrival (its media
    /// clock the sender's own) rather than by PTP: no transit is judged.
    arrival: bool,
    /// Whether the session has a PTP clock with a time, to be timed by
    /// should the description say the media clock is derived from it.
    ptp_ready: bool,
    /// Whether [`ReceiveEvent::KeptOnArrival`] was said since the last
    /// description that did not ask for PTP.
    kept_said: bool,
    /// Whether the stream is played from arrival because of a
    /// synchronisation failure ([`Reanchoring::sync_failed`]): it returns
    /// to PTP only on a changed description or when asked.
    sync_retimed: bool,
}

impl Reanchoring {
    /// For `stream`, whose description can be read again from `source`,
    /// read `read_behind_frames` behind the clock.
    #[cfg(test)]
    pub(crate) fn new(stream: &StreamInfo, source: SourceKind, read_behind_frames: u32) -> Self {
        Self::new_clocked(
            stream,
            MediaClockKind::from_stream(stream),
            false,
            source,
            read_behind_frames,
        )
    }

    /// For `stream`, whose description can be read again from `source` and
    /// says its media clock is `kind`, read `read_behind_frames` behind the
    /// clock, played from its packets' arrival (`arrival`) or by PTP.
    pub(crate) fn new_clocked(
        stream: &StreamInfo,
        kind: MediaClockKind,
        arrival: bool,
        source: SourceKind,
        read_behind_frames: u32,
    ) -> Self {
        Reanchoring {
            watch: TransitWatch::new(stream.sample_rate, read_behind_frames),
            state: State::Playing,
            current: stream.clone(),
            pending: None,
            stopped_pending: None,
            last_transit: None,
            sender: None,
            senders: [None; crate::merge::MAX_LEGS],
            source,
            last_request_ns: None,
            last_restart_ns: None,
            clock_said: false,
            last_taken_ns: None,
            stop_asked: false,
            resume: None,
            ignored: Throttled::default(),
            elsewhere: Throttled::default(),
            protected_since_ns: None,
            sample_rate: stream.sample_rate,
            kind,
            arrival,
            ptp_ready: false,
            kept_said: false,
            sync_retimed: false,
        }
    }

    /// A synchronisation failure was found, the sender's clock `ppm` from
    /// PTP: said, and, with `retime` and the stream playing by PTP, played
    /// from its packets' arrival from here ([`Retime::Arrival`] with
    /// [`Why::SyncFailure`]).
    pub(crate) fn sync_failed(
        &mut self,
        ppm: f64,
        retime: bool,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let retime = retime
            && !self.arrival
            && self.state == State::Playing
            && self.protected_since_ns.is_none();
        events.push(ReceiveEvent::SyncFailure {
            ppm,
            retimed: retime,
        });
        if !retime {
            return Vec::new();
        }
        self.arrival = true;
        self.sync_retimed = true;
        self.kept_said = false;
        self.pending = None;
        self.stopped_pending = None;
        self.last_transit = None;
        self.watch.rearm();
        vec![Action::Retime(Retime::Arrival(Why::SyncFailure { ppm }))]
    }

    /// Asked to play a stream retimed for a synchronisation failure by PTP
    /// again (the operator's way back): at the offset it was played by.
    /// Nothing for any other stream.
    ///
    /// Refused, with the reason said ([`ReceiveEvent::ReturnToPtpRefused`])
    /// and given back, under the same guards as the way back on a changed
    /// description: while the stream is held or silent for a protected
    /// description (neither is overridden), without a PTP lock the session
    /// trusts, or when its packets do not follow PTP at the offset.
    pub(crate) fn return_to_ptp(
        &mut self,
        events: &mut Vec<ReceiveEvent>,
    ) -> Result<Vec<Action>, String> {
        let why = if !self.sync_retimed {
            Some("it is not timed from its own packets for a sync failure".to_string())
        } else {
            self.ptp_refusal(self.current.media_clock_offset.unwrap_or(0))
        };
        if let Some(why) = why {
            events.push(ReceiveEvent::ReturnToPtpRefused { why: why.clone() });
            return Err(why);
        }
        let offset = self.current.media_clock_offset.unwrap_or(0);
        Ok(self.back_by_ptp(offset, events))
    }

    /// Why a stream retimed for a synchronisation failure cannot be played
    /// by PTP at `offset` now, if it cannot: held, silent for a protected
    /// description, no PTP lock trusted, or packets that do not follow PTP
    /// there.
    fn ptp_refusal(&self, offset: u32) -> Option<String> {
        if self.protected_since_ns.is_some() {
            Some("it is silent for a protected description".to_string())
        } else if self.holding() {
            Some("it is held".to_string())
        } else if !self.ptp_ready {
            Some("this receiver has no PTP lock it trusts for it".to_string())
        } else if !self.possible(self.transit_at(offset)) {
            Some(format!("its packets do not follow PTP at offset {offset}"))
        } else {
            None
        }
    }

    /// Plays a stream retimed for a synchronisation failure by PTP again,
    /// at `offset`: only once [`Reanchoring::ptp_refusal`] finds nothing,
    /// so it is playing and not protected, and its state is left as it is.
    fn back_by_ptp(&mut self, offset: u32, events: &mut Vec<ReceiveEvent>) -> Vec<Action> {
        debug_assert!(self.protected_since_ns.is_none() && !self.holding());
        self.sync_retimed = false;
        self.arrival = false;
        self.kept_said = false;
        self.pending = None;
        self.stopped_pending = None;
        self.last_transit = None;
        self.current.media_clock_offset = Some(offset);
        self.watch.rearm();
        events.push(ReceiveEvent::RetimedByPtp { offset });
        vec![Action::Retime(Retime::Ptp(offset))]
    }

    /// A description heard while the stream is retimed for a
    /// synchronisation failure: the way back to PTP. Unchanged from the one
    /// played by (a repeated announcement), nothing; changed, and asking
    /// for a media clock derived from PTP, played by PTP again when it
    /// could be at the start and its packets fit its offset. `None`: the
    /// description is for the usual rules (one the stream cannot be played
    /// by, or a media clock not derived from PTP).
    fn described_after_sync_failure(
        &mut self,
        fresh: &StreamInfo,
        kind: &MediaClockKind,
        events: &mut Vec<ReceiveEvent>,
    ) -> Option<Vec<Action>> {
        if *fresh == self.current {
            return Some(Vec::new());
        }
        if !kind.follows_reference() {
            // No longer a PTP stream at all: as for any other.
            self.sync_retimed = false;
            return None;
        }
        let comparison = compare(&self.current, fresh).ok()?;
        let offset = match kind {
            MediaClockKind::Direct { offset } => *offset,
            _ => fresh.media_clock_offset.unwrap_or(0),
        };
        let why = if comparison.clock.is_some() {
            Some(format!(
                "it names another reference clock ({})",
                clock_words(&fresh.ref_clock)
            ))
        } else {
            self.ptp_refusal(offset)
        };
        if let Some(why) = why {
            if !self.kept_said {
                self.kept_said = true;
                events.push(ReceiveEvent::KeptOnArrival { why });
            }
            return Some(Vec::new());
        }
        let mut taken = fresh.clone();
        taken.media_clock_offset = Some(offset);
        self.current = taken;
        self.kind = kind.clone();
        self.clock_said = false;
        Some(self.back_by_ptp(offset, events))
    }

    /// Whether the stream is played from its packets' arrival, not by PTP.
    #[cfg(test)]
    pub(crate) fn arrival(&self) -> bool {
        self.arrival
    }

    /// Says whether the session has a PTP clock it would time a stream by
    /// now: locked, and with no more jitter than a wire gives, as
    /// [`crate::receive_session::choose_timing`] asks (looked at before a
    /// description read again is given). Played from arrival, the session
    /// gives each packet's transit by that clock at offset 0, for a
    /// description that asks for PTP to be checked against.
    pub(crate) fn set_ptp_ready(&mut self, ready: bool) {
        self.ptp_ready = ready;
    }

    fn offset(&self) -> u32 {
        if self.arrival {
            return 0;
        }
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

    /// Whether the stream is seen to no longer be what it is played by:
    /// held, as its timestamps are impossible, or stopped (no packet of
    /// it taken for a second, as when it changed format or address and
    /// every packet is refused or goes elsewhere). Neither can be made by
    /// forged packets while the sender's own still arrive and fit. Packets
    /// refused are not a sign by themselves: the receiver refuses a wrong
    /// payload type or size before it looks at who sent it, so anyone can
    /// send them.
    fn failing(&self, now_ns: i64) -> bool {
        let stopped = self
            .last_taken_ns
            .is_none_or(|at| now_ns - at >= STOPPED_NS);
        self.holding() || stopped
    }

    fn possible(&self, transit: Option<i32>) -> bool {
        transit.is_some_and(|t| self.watch.possible(t))
    }

    /// Whether the description may be asked for now, unforced.
    fn request_due(&self, now_ns: i64) -> bool {
        self.last_request_ns
            .is_none_or(|at| now_ns - at >= REQUEST_GAP_NS)
    }

    fn request(&mut self, now_ns: i64, forced: bool, actions: &mut Vec<Action>) {
        if self.source == SourceKind::Fixed {
            return;
        }
        if forced || self.request_due(now_ns) {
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
        self.stopped_pending = None;
        self.watch.rearm();
        actions.push(Action::Reanchor(offset));
        held
    }

    fn told(&mut self) {
        if let State::Holding { told, .. } = &mut self.state {
            *told = true;
        }
    }

    /// Whether playback is being held.
    pub(crate) fn holding(&self) -> bool {
        matches!(self.state, State::Holding { .. })
    }

    /// Whether a sender restart was seen in the last minute.
    fn just_restarted(&self, now_ns: i64) -> bool {
        self.last_restart_ns
            .is_some_and(|at| now_ns - at <= RESTART_WINDOW_NS)
    }

    /// The timestamps were judged impossible: a kept offset that fits is
    /// taken; otherwise playback is held and the description asked for.
    fn impossible(
        &mut self,
        now_ns: i64,
        transit_frames: i32,
        actions: &mut Vec<Action>,
        events: &mut Vec<ReceiveEvent>,
    ) {
        events.push(ReceiveEvent::TimestampsImpossible {
            transit_ns: self.frames_ns(transit_frames as i64),
        });
        // A changed offset heard lately that fits: taken at once.
        let kept = self
            .pending
            .filter(|(_, until)| now_ns <= *until)
            .map(|(offset, _)| offset);
        if let Some(offset) = kept.filter(|o| self.possible(self.transit_at(*o))) {
            let from = self.offset();
            self.current.media_clock_offset = Some(offset);
            events.push(ReceiveEvent::DescriptionChanged { from, to: offset });
            let held_ns = self.reanchor(offset, now_ns, actions);
            events.push(ReceiveEvent::Reanchored { offset, held_ns });
            return;
        }
        self.pending = None;
        self.state = State::Holding {
            since_ns: now_ns,
            told: false,
            reported_ns: now_ns,
            gave_up: false,
        };
        actions.push(Action::Hold(self.offset()));
        match self.source {
            SourceKind::Fixed => events.push(ReceiveEvent::NoFreshDescription),
            from => {
                events.push(ReceiveEvent::WaitingForDescription { from });
                self.request(now_ns, true, actions);
            }
        }
    }

    /// Whether a check after a sleep is under way, and for how many
    /// sleeps: the session gives no transit until the clock has acted on
    /// that many and is locked again.
    pub(crate) fn resuming(&self) -> Option<u64> {
        self.resume.map(|resume| resume.sleeps)
    }

    /// The machine slept for `slept_ns`, the record's count of sleeps now
    /// `sleeps`. Not a sender restart by itself: what the newest packet
    /// said, and any run of packets towards a verdict, are forgotten (they
    /// were read by the clock from before the sleep), and from the next
    /// packets with a clock again the timestamps are checked at once
    /// ([`RESUME_PACKETS`] in a row, not a second): agreeing, playing
    /// again; impossible, held and the description asked for, as on a
    /// verdict. Playback is held meanwhile by the anchor (see
    /// [`MediaAnchor::asleep`]).
    pub(crate) fn resumed(
        &mut self,
        now_ns: i64,
        sleeps: u64,
        slept_ns: i64,
        events: &mut Vec<ReceiveEvent>,
    ) {
        events.push(ReceiveEvent::Slept { slept_ns });
        self.last_transit = None;
        self.watch.forget_run();
        let since_ns = self.resume.map_or(now_ns, |resume| resume.since_ns);
        self.resume = Some(Resume {
            sleeps,
            since_ns,
            possible: 0,
            impossible: 0,
        });
    }

    /// The check after a sleep is over: the anchor says so with what is
    /// done next.
    fn checked(&mut self, now_ns: i64, actions: &mut Vec<Action>) -> Option<i64> {
        let resume = self.resume.take()?;
        actions.push(Action::Checked(resume.sleeps));
        Some(now_ns - resume.since_ns)
    }

    /// One packet while a check after a sleep is under way.
    fn resume_packet(
        &mut self,
        now_ns: i64,
        transit_frames: Option<i32>,
        actions: &mut Vec<Action>,
        events: &mut Vec<ReceiveEvent>,
    ) {
        let Some(resume) = &mut self.resume else {
            return;
        };
        let Some(transit) = transit_frames else {
            resume.possible = 0;
            resume.impossible = 0;
            return;
        };
        if self.watch.possible(transit) {
            resume.possible += 1;
            resume.impossible = 0;
        } else {
            resume.impossible += 1;
            resume.possible = 0;
        }
        let (possible, impossible) = (resume.possible, resume.impossible);
        if possible >= RESUME_PACKETS {
            let held_ns = self.checked(now_ns, actions).unwrap_or(0);
            match self.state {
                // Held before the sleep: still held, the watch as it was.
                State::Holding { .. } => actions.push(Action::Hold(self.offset())),
                State::Playing => {
                    let offset = self.offset();
                    self.reanchor(offset, now_ns, actions);
                    events.push(ReceiveEvent::CheckedAfterSleep { held_ns });
                }
            }
        } else if impossible >= RESUME_PACKETS {
            self.checked(now_ns, actions);
            self.watch.disarm();
            match self.state {
                // Held before the sleep and still: held as it was, since
                // when it was, the minute's lines and the 5 minutes kept.
                State::Holding { .. } => actions.push(Action::Hold(self.offset())),
                State::Playing => self.impossible(now_ns, transit, actions, events),
            }
        }
    }

    /// One packet: when it arrived, its transit at the current offset if
    /// there is a clock, the clock's generation, and where it came from.
    pub(crate) fn packet(
        &mut self,
        now_ns: i64,
        transit_frames: Option<i32>,
        generation: u64,
        sender: Option<IpAddr>,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        self.last_taken_ns = Some(now_ns);
        self.stop_asked = false;
        if sender.is_some() {
            self.sender = sender;
        }
        if transit_frames.is_some() {
            self.last_transit = transit_frames;
        }
        // Silent for a protected description: no packet is judged or
        // played until a readable one follows.
        if self.protected_since_ns.is_some() {
            return actions;
        }
        // Played from its packets' arrival, there is no transit to judge:
        // a check after a sleep is over with the first packet.
        if self.arrival {
            if let Some(held_ns) = self.checked(now_ns, &mut actions) {
                match self.state {
                    State::Holding { .. } => actions.push(Action::Hold(0)),
                    State::Playing => {
                        self.reanchor(0, now_ns, &mut actions);
                        events.push(ReceiveEvent::CheckedAfterSleep { held_ns });
                    }
                }
            }
            return actions;
        }
        if self.resume.is_some() {
            self.resume_packet(now_ns, transit_frames, &mut actions, events);
            return actions;
        }
        if self.returned(now_ns, transit_frames, &mut actions, events) {
            return actions;
        }
        match self.watch.packet(now_ns, transit_frames, generation) {
            Some(TransitVerdict::Impossible { transit_frames }) => {
                self.impossible(now_ns, transit_frames, &mut actions, events);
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

    /// Whether the stream is stopped: it has played, and no packet of it
    /// was taken for [`STOPPED_NS`].
    fn stopped(&self, now_ns: i64) -> bool {
        self.last_taken_ns
            .is_some_and(|at| now_ns - at >= STOPPED_NS)
    }

    /// The first packet with a transit since a changed description was
    /// kept while the stream was stopped: taken at once, re-anchored on,
    /// if the packet is impossible at the offset played by and possible at
    /// the kept one (as a kept offset is taken on a verdict); otherwise
    /// dropped. Whether it was taken.
    fn returned(
        &mut self,
        now_ns: i64,
        transit_frames: Option<i32>,
        actions: &mut Vec<Action>,
        events: &mut Vec<ReceiveEvent>,
    ) -> bool {
        let Some((to, heard_ns)) = self.stopped_pending else {
            return false;
        };
        if now_ns - heard_ns > STOPPED_DESCRIPTION_KEPT_NS {
            self.stopped_pending = None;
            return false;
        }
        if transit_frames.is_none() || self.holding() {
            return false;
        }
        self.stopped_pending = None;
        if self.possible(transit_frames) || !self.possible(self.transit_at(to)) {
            return false;
        }
        let from = self.offset();
        self.current.media_clock_offset = Some(to);
        events.push(ReceiveEvent::DescriptionChanged { from, to });
        self.reanchor(to, now_ns, actions);
        events.push(ReceiveEvent::ReanchoredOnReturn { offset: to });
        true
    }

    /// The sender restarted.
    pub(crate) fn restarted(
        &mut self,
        now_ns: i64,
        kind: RestartKind,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        events.push(ReceiveEvent::SenderRestarted { kind });
        self.last_restart_ns = Some(now_ns);
        let mut actions = Vec::new();
        // Its description may have changed with it: looked at, at most
        // once in REQUEST_GAP_NS; while held for good reason, asked again.
        let forced = matches!(self.state, State::Holding { told: true, .. });
        if let State::Holding { told, .. } = &mut self.state {
            *told = false;
        }
        self.request(now_ns, forced, &mut actions);
        actions
    }

    /// Time passing, called often: says how long playback has been held,
    /// once a minute (asking for the description again with it), and
    /// plainly after 5 minutes that waiting may not help.
    pub(crate) fn tick(&mut self, now_ns: i64, events: &mut Vec<ReceiveEvent>) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(since_ns) = self.protected_since_ns {
            // Silent: ended if the stream is seen to fail, or the
            // description is still protected after the time one is kept;
            // meanwhile the description is asked for, to resume on.
            if self.failing(now_ns) || now_ns - since_ns >= STOPPED_DESCRIPTION_KEPT_NS {
                actions.push(Action::End(protected_reason(
                    "protected (SRTP)",
                    "it is stopped",
                )));
            } else {
                self.request(now_ns, false, &mut actions);
            }
            return actions;
        }
        if self.pending.is_some_and(|(_, until)| now_ns > until) {
            self.pending = None;
        }
        // A stream that stopped (none of its packets taken for a second)
        // may have changed format or address: the description is asked
        // for once, so that a repeat of one already heard is given again
        // and can end the session. At most once in REQUEST_GAP_NS, so
        // that a sender that keeps stopping is not asked every time: a
        // stop too soon after the last request is asked about once due.
        // (Held, it is asked for once a minute anyway; after a sleep, the
        // check under way has its own time limit.)
        if !self.stop_asked
            && !self.holding()
            && self.resume.is_none()
            && self.request_due(now_ns)
            && self
                .last_taken_ns
                .is_some_and(|at| now_ns - at >= STOPPED_NS)
        {
            self.stop_asked = true;
            self.request(now_ns, false, &mut actions);
        }
        // No packet to check by after a sleep: playing again (or held, as
        // before it), the packets judged as ever from here.
        if self
            .resume
            .is_some_and(|resume| now_ns - resume.since_ns >= RESUME_WAIT_NS)
        {
            let held_ns = self.checked(now_ns, &mut actions).unwrap_or(0);
            match self.state {
                State::Holding { .. } => actions.push(Action::Hold(self.offset())),
                State::Playing => {
                    let offset = self.offset();
                    self.reanchor(offset, now_ns, &mut actions);
                    events.push(ReceiveEvent::CheckedAfterSleep { held_ns });
                }
            }
        }
        let State::Holding {
            since_ns,
            reported_ns,
            gave_up,
            ..
        } = self.state
        else {
            return actions;
        };
        let from = self.source;
        if !gave_up && now_ns - since_ns >= GIVE_UP_NS {
            events.push(ReceiveEvent::GaveUpWaiting { from });
            if let State::Holding {
                gave_up,
                reported_ns,
                ..
            } = &mut self.state
            {
                *gave_up = true;
                *reported_ns = now_ns;
            }
        } else if now_ns - reported_ns >= REPORT_GAP_NS {
            events.push(ReceiveEvent::StillWaiting {
                waited_ns: now_ns - since_ns,
                from,
            });
            if let State::Holding { reported_ns, .. } = &mut self.state {
                *reported_ns = now_ns;
            }
            self.request(now_ns, true, &mut actions);
        }
        actions
    }

    /// The description read again offers the stream only as a protected
    /// one (`said` says so). Once the sender encrypts, its audio is noise,
    /// so a description from the stream's own sender (the same address as
    /// its packets; or asked of the device itself over RTSP) makes the
    /// stream silent at once, said once, with the session kept. It plays
    /// again when a readable description from the sender follows
    /// ([`Reanchoring::described`]). It ends the session only under the
    /// rule for any description the stream cannot be played by: the
    /// stream is seen to fail (held, or no packet taken for a second), or
    /// the protected description is still the current one after
    /// [`STOPPED_DESCRIPTION_KEPT_NS`] (checked in [`Reanchoring::tick`]).
    ///
    /// Its origin is tested first, as for any description read again
    /// ([`Reanchoring::heard_from_sender`]); a protected description changes no
    /// source the group is joined for (the caller offers none from it).
    ///
    /// The limit of this: a host that can send from the sender's address
    /// can silence a stream by announcing it as protected. It could
    /// already put its own audio in the stream's place from there, so it
    /// gains little; and silence is chosen over noise.
    pub(crate) fn described_protected(
        &mut self,
        now_ns: i64,
        from: Option<IpAddr>,
        said: String,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        if !self.heard_from_sender(now_ns, from, events) {
            return Vec::new();
        }
        if self.failing(now_ns) {
            return vec![Action::End(protected_reason(&said, "it is stopped"))];
        }
        if self.protected_since_ns.is_some() {
            return Vec::new();
        }
        self.protected_since_ns = Some(now_ns);
        events.push(ReceiveEvent::DescriptionRefused {
            reason: protected_reason(&said, "it is silent until a readable description follows"),
        });
        vec![Action::Hold(self.offset())]
    }

    /// A description taken that asks for the stream to be timed the other
    /// way (see [`Reanchoring::described_clocked`]).
    fn retime(
        &mut self,
        now_ns: i64,
        fresh: StreamInfo,
        kind: MediaClockKind,
        comparison: &Comparison,
        actions: &mut Vec<Action>,
        events: &mut Vec<ReceiveEvent>,
    ) {
        let offset = match kind {
            MediaClockKind::Direct { offset } => offset,
            _ => fresh.media_clock_offset.unwrap_or(0),
        };
        if !self.arrival {
            // As for a changed offset: taken only when the packets already
            // say so (held, or the newest impossible at the offset played
            // by), so that a forged announcement, even after a forged
            // restart, cannot move a stream that plays well off PTP.
            let followed = self.holding()
                || (self.last_transit.is_some() && !self.possible(self.last_transit));
            if !followed {
                if self.ignored.due(now_ns).is_some() {
                    events.push(ReceiveEvent::ChangeIgnored {
                        what: format!(
                            "media clock {} → {kind}, its packets still following PTP",
                            self.kind
                        ),
                    });
                }
                return;
            }
        }
        if self.arrival {
            let why = if comparison.clock.is_some() {
                Some(format!(
                    "it names another reference clock ({})",
                    clock_words(&fresh.ref_clock)
                ))
            } else if !self.ptp_ready {
                Some("this receiver has no PTP lock it trusts for it".to_string())
            } else if !self.possible(self.transit_at(offset)) {
                // The newest packet's transit by PTP, read at the new
                // offset: a description its packets do not follow is not
                // taken.
                Some(format!("its packets do not follow PTP at offset {offset}"))
            } else {
                None
            };
            if let Some(why) = why {
                if !self.kept_said {
                    self.kept_said = true;
                    events.push(ReceiveEvent::KeptOnArrival { why });
                }
                return;
            }
        }
        events.push(ReceiveEvent::MediaClockChanged {
            from: self.kind.clone(),
            to: kind.clone(),
        });
        self.kind = kind;
        self.arrival = !self.arrival;
        self.sync_retimed = false;
        self.kept_said = false;
        self.clock_said = false;
        self.pending = None;
        self.stopped_pending = None;
        self.last_transit = None;
        let mut taken = fresh;
        taken.media_clock_offset = Some(offset);
        self.current = taken;
        self.state = State::Playing;
        self.watch.rearm();
        if self.arrival {
            actions.push(Action::Retime(Retime::Arrival(Why::from_media_clock(
                &self.kind,
            ))));
            events.push(ReceiveEvent::RetimedFromPackets {
                kind: self.kind.clone(),
            });
        } else {
            actions.push(Action::Retime(Retime::Ptp(offset)));
            events.push(ReceiveEvent::RetimedByPtp { offset });
        }
    }

    /// The test of origin every description read again passes before it is
    /// acted on, readable or protected: asked of the device itself
    /// (`from` is `None`), or [`Reanchoring::vouched`] for. One from
    /// elsewhere is counted and said at most once a minute (while no
    /// packet has come there is no sender to name, and it is only
    /// ignored).
    fn heard_from_sender(
        &mut self,
        now_ns: i64,
        from: Option<IpAddr>,
        events: &mut Vec<ReceiveEvent>,
    ) -> bool {
        let Some(from) = from else {
            return true;
        };
        match self.vouched(from) {
            Ok(()) => true,
            Err(None) => false,
            Err(Some(sender)) => {
                if let Some(count) = self.elsewhere.due(now_ns) {
                    events.push(ReceiveEvent::AnnouncementFromElsewhere {
                        from,
                        sender,
                        count,
                    });
                }
                false
            }
        }
    }

    /// The address the stream's packets are arriving from: the one
    /// announcements are vouched by ([`Reanchoring::vouched`]); none
    /// before the first packet.
    pub(crate) fn sender(&self) -> Option<IpAddr> {
        self.sender
    }

    /// Whether an announcement from `from` is of the stream's own sender:
    /// the address its packets are arriving from. `Err` holds that
    /// address, none while no packet has come (nothing is accepted
    /// before the first). The one test every announcement of the stream
    /// passes before it is acted on: [`Reanchoring::described`] and
    /// [`Reanchoring::described_protected`] (both through
    /// [`Reanchoring::heard_from_sender`]), and a change of the sources the group
    /// is joined for.
    pub(crate) fn vouched(&self, from: IpAddr) -> Result<(), Option<IpAddr>> {
        match self.sender {
            Some(sender) if sender == from => Ok(()),
            _ if self.senders.contains(&Some(from)) => Ok(()),
            sender => Err(sender),
        }
    }

    /// For a stream received on two or more legs: where each leg's copies
    /// of the stream come from (a copy of a packet played, or the packet
    /// played), by leg, none for a leg not heard. An announcement from
    /// any of them is the sender's own, as one from the address the
    /// packet played last came from is ([`Reanchoring::vouched`]): with
    /// legs sent from different addresses, the leg whose copy comes first
    /// changes from packet to packet, and a sender restart must be
    /// followed whichever it is. At most [`crate::merge::MAX_LEGS`] are
    /// kept. Never called for a stream on one leg.
    pub(crate) fn set_senders(&mut self, senders: &[Option<IpAddr>]) {
        self.senders = [None; crate::merge::MAX_LEGS];
        for (kept, sender) in self.senders.iter_mut().zip(senders) {
            *kept = *sender;
        }
    }

    /// A description of the stream was read again (or reading it failed):
    /// from the address `from` it was announced from, when it was
    /// announced (SAP; `None` when it was asked of the device itself).
    ///
    /// It is acted on only when announced from the stream's own sender,
    /// and then: a description the stream cannot be played by ends the
    /// session only when the stream is seen to fail the old one (held, or
    /// no packet taken for a second); a changed offset is taken only
    /// while held, or in the minute after a sender restart when the newest
    /// packet is impossible at the old offset and possible at the new.
    /// Otherwise a change in it is said, at most once a minute, and nothing
    /// more, so that a forged announcement, even after a forged restart,
    /// cannot stop or shift a stream that plays well. (A protected
    /// description is the one thing that silences a stream that plays
    /// well: see [`Reanchoring::described_protected`].)
    pub(crate) fn described(
        &mut self,
        now_ns: i64,
        from: Option<IpAddr>,
        fresh: Result<StreamInfo, String>,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let kind = match &fresh {
            Ok(fresh) => MediaClockKind::from_stream(fresh),
            Err(_) => MediaClockKind::Unstated,
        };
        self.described_clocked(now_ns, from, fresh, kind, events)
    }

    /// As [`Reanchoring::described`], the description saying the media
    /// clock is `kind` ([`MediaClockKind::of`]).
    ///
    /// A change of kind that changes how the stream is timed (to or from
    /// `mediaclk:sender`) is taken under the same rule as a changed
    /// offset: only from the stream's own sender, only while held or in
    /// the minute after a sender restart, and only when the packets already
    /// follow it; otherwise it is said ([`ReceiveEvent::ChangeIgnored`] or
    /// [`ReceiveEvent::KeptOnArrival`]) and nothing more. To `sender`: the
    /// stream is held, or its newest packet is impossible at the offset
    /// played by; it is then played from its packets' arrival
    /// ([`Retime::Arrival`]). To `direct`: the session has a PTP lock it
    /// trusts (as [`crate::receive_session::choose_timing`] judges one),
    /// the description names the same kind of reference clock, and the
    /// newest packet's transit by PTP is possible at the new offset; it is
    /// then played by PTP at that offset ([`Retime::Ptp`]).
    pub(crate) fn described_clocked(
        &mut self,
        now_ns: i64,
        from: Option<IpAddr>,
        fresh: Result<StreamInfo, String>,
        kind: MediaClockKind,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        // No packet yet means no restart and no verdict: nothing to act on.
        if !self.heard_from_sender(now_ns, from, events) {
            return actions;
        }
        // A readable description from the sender after a protected one:
        // playing again (judged by its packets as ever from here).
        if fresh.is_ok() && self.protected_since_ns.take().is_some() {
            let offset = self.offset();
            self.reanchor(offset, now_ns, &mut actions);
        }
        let fresh = match fresh {
            Ok(fresh) => fresh,
            Err(error) => {
                if self.holding() {
                    events.push(ReceiveEvent::DescriptionFailed { error });
                }
                return actions;
            }
        };
        // Retimed for a synchronisation failure: back to PTP on a changed
        // description from its sender, never on the clocks seeming to agree.
        if self.sync_retimed {
            if let Some(back) = self.described_after_sync_failure(&fresh, &kind, events) {
                actions.extend(back);
                return actions;
            }
        }
        let acting = self.holding() || self.just_restarted(now_ns);
        let mut comparison = compare(&self.current, &fresh);
        // Played from arrival, the offset is not used.
        if let (true, Ok(comparison)) = (self.arrival, &mut comparison) {
            comparison.offset = None;
        }
        // Whether the description asks for the stream to be timed the
        // other way: by PTP when it is played from arrival, or the reverse.
        let retime = kind.follows_reference() == self.arrival;
        if !retime {
            self.kept_said = false;
        }
        let failing = self.failing(now_ns);
        if let Err(refused) = &comparison {
            if failing {
                let reason = refused.reason().to_string();
                events.push(ReceiveEvent::DescriptionRefused {
                    reason: reason.clone(),
                });
                actions.push(Action::End(reason));
                return actions;
            }
        }
        // Stopped, playing (not held) and with no restart: a changed
        // offset is kept for the packets' return, the newest only; one
        // with the offset played by clears it. Nothing is acted on now.
        if let (
            false,
            true,
            false,
            Ok(Comparison {
                clock: None,
                offset,
                ..
            }),
        ) = (acting, self.stopped(now_ns), retime, &comparison)
        {
            let kept = self.stopped_pending.map(|(kept, _)| kept);
            self.stopped_pending = offset.map(|(_, to)| (to, now_ns));
            // Said once for each offset kept, however often repeated.
            if let Some((from, to)) = offset.filter(|(_, to)| kept != Some(*to)) {
                events.push(ReceiveEvent::DescriptionKeptWhileStopped { from, to });
            }
            return actions;
        }
        if !acting || comparison.is_err() {
            let what = match &comparison {
                Err(refused) => Some(
                    refused
                        .reason()
                        .trim_start_matches("the stream's description changed: ")
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                ),
                Ok(_) if retime => Some(format!("media clock {} → {kind}", self.kind)),
                Ok(Comparison {
                    offset: Some((from, to)),
                    ..
                }) => Some(format!("media clock offset {from} → {to}")),
                Ok(Comparison {
                    clock: Some(clock), ..
                }) => Some(format!("reference clock {}", clock_words(clock))),
                Ok(_) => None,
            };
            if let Some(what) = what {
                if self.ignored.due(now_ns).is_some() {
                    events.push(ReceiveEvent::ChangeIgnored { what });
                }
            }
            return actions;
        }
        let Ok(comparison) = comparison else {
            return actions;
        };
        if retime {
            self.retime(now_ns, fresh, kind, &comparison, &mut actions, events);
            return actions;
        }
        self.kind = kind;
        // Played from arrival, the reference clock it names is not used.
        if let Some(clock) = comparison.clock.as_ref().filter(|_| !self.arrival) {
            // Not the clock the stream is played by: nothing of it is
            // taken, and the next description is waited for.
            if !self.clock_said {
                self.clock_said = true;
                events.push(ReceiveEvent::ClockReferenceChanged {
                    now: clock_words(clock),
                });
            }
            return actions;
        }
        self.clock_said = false;
        if let Some(grandmaster) = comparison.grandmaster {
            events.push(ReceiveEvent::GrandmasterNamed { grandmaster });
        }
        let old = self.offset();
        let offset = comparison.offset.map(|(_, to)| to);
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
                    self.watch.disarm();
                    self.told();
                    actions.push(Action::Hold(to));
                }
            }
            (State::Holding { told, .. }, None) => {
                if !told {
                    events.push(ReceiveEvent::DescriptionUnchanged);
                }
                self.told();
            }
            (State::Playing, Some(to)) => {
                // Taken while playing only if the timestamps already
                // follow it: the newest packet impossible at the old
                // offset (re-announced before the verdict), possible at
                // the new. Otherwise kept, to be taken only on that
                // verdict, which forged packets cannot bring about while
                // the sender's own still fit.
                let followed = self.last_transit.is_some()
                    && !self.possible(self.last_transit)
                    && self.possible(then);
                if followed {
                    events.push(ReceiveEvent::DescriptionChanged { from: old, to });
                    self.current.media_clock_offset = Some(to);
                    self.reanchor(to, now_ns, &mut actions);
                    events.push(ReceiveEvent::Reanchored {
                        offset: to,
                        held_ns: 0,
                    });
                } else if self.pending.is_none_or(|(kept, _)| kept != to) {
                    // Said once for each offset, however often repeated.
                    events.push(ReceiveEvent::DescriptionChanged { from: old, to });
                    self.pending = Some((to, now_ns + RESTART_WINDOW_NS));
                    events.push(ReceiveEvent::ChangeNotYetFollowed { to });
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
    use anyway_stream_proto::pcm::Encoding;
    use std::net::Ipv4Addr;

    const RATE: u32 = 48_000;
    const MS: i64 = 1_000_000;
    /// An illustrative transit of about half a day, in frames.
    const HALF_DAY: i32 = -2_000_000_000;
    /// Read 10 ms behind, as by default.
    const BEHIND: u32 = 480;
    const SENDER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 5));
    const STRANGER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 66));

    #[test]
    fn an_anchor_is_read_as_written_and_counts_its_epochs() {
        let mut writer = AnchorWriter::new(1234);
        let anchor = writer.reader();
        let first = anchor.try_read().unwrap();
        assert_eq!((first.offset, first.playing, first.epoch), (1234, true, 0));
        writer.hold(99);
        assert_eq!(
            anchor.read(),
            Anchor {
                offset: 99,
                playing: false,
                epoch: 0,
                checked: 0
            }
        );
        writer.reanchor(u32::MAX);
        assert_eq!(
            anchor.read(),
            Anchor {
                offset: u32::MAX,
                playing: true,
                epoch: 1,
                checked: 0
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
        let mut watch = TransitWatch::new(RATE, BEHIND);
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
        let mut watch = TransitWatch::new(RATE, BEHIND);
        // 900 ms late, steadily: a bad network, not a wrong offset.
        assert!(feed(&mut watch, 0, 10_000, Some(43_200), 0).is_empty());
        // A backlog of 50 packets 1.4 s old, read in the same instant,
        // then the stream in time again.
        for _ in 0..50 {
            assert_eq!(watch.packet(10_000 * MS, Some(67_200), 0), None);
        }
        assert!(feed(&mut watch, 10_001, 2_000, Some(53), 0).is_empty());
        assert!(!watch.impossible());
    }

    /// A stream 1.2 s late, read 1.5 s behind (`--link-offset-ms 1500`),
    /// plays: its transit is within the read-behind and a second.
    #[test]
    fn a_stream_read_far_behind_may_be_as_late_as_it_is_read() {
        let mut watch = TransitWatch::new(RATE, 1500 * 48);
        assert!(feed(&mut watch, 0, 10_000, Some(1200 * 48), 0).is_empty());
        assert!(!watch.impossible());
        // 2.4 s late is within it too; 2.6 s is not.
        assert!(feed(&mut watch, 10_000, 3_000, Some(2400 * 48), 0).is_empty());
        assert_eq!(feed(&mut watch, 13_000, 3_000, Some(2600 * 48), 0).len(), 1);
        // Read 10 ms behind, the limit is 1 s.
        let mut near = TransitWatch::new(RATE, BEHIND);
        assert_eq!(feed(&mut near, 0, 3_000, Some(1200 * 48), 0).len(), 1);
    }

    #[test]
    fn a_relock_or_a_step_starts_the_count_again() {
        let mut watch = TransitWatch::new(RATE, BEHIND);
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
        let mut watch = TransitWatch::new(RATE, BEHIND);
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
        assert_eq!(taken.clock, None);
        assert_eq!(compare(&old, &old).unwrap().offset, None);
        // No offset in a description is offset 0, as at the start.
        let mut none = stream(0);
        none.media_clock_offset = None;
        assert_eq!(compare(&stream(0), &none).unwrap().offset, None);
        // Another kind of clock is waited out, not refused.
        let mut local = stream(1000);
        local.ref_clock = RefClock::Local;
        assert_eq!(compare(&old, &local).unwrap().clock, Some(RefClock::Local));

        let refused = |change: fn(&mut StreamInfo)| {
            let mut new = stream(1000);
            change(&mut new);
            compare(&old, &new).unwrap_err().reason().to_string()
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
        assert!(refused(|s| s.channels = 1).ends_with("start receiving it again"));
    }

    /// Runs `ms` milliseconds of packets from the sender at `transit`
    /// through `r`, from `from_ms`, gathering what it decides.
    fn run(
        r: &mut Reanchoring,
        from_ms: i64,
        ms: i64,
        transit: Option<i32>,
        gen: u64,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        (from_ms..from_ms + ms)
            .flat_map(|t| r.packet(t * MS, transit, gen, Some(SENDER), events))
            .collect()
    }

    fn sap(offset: u32) -> (Option<IpAddr>, Result<StreamInfo, String>) {
        (Some(SENDER), Ok(stream(offset)))
    }

    fn described(
        r: &mut Reanchoring,
        at_ms: i64,
        (from, fresh): (Option<IpAddr>, Result<StreamInfo, String>),
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        r.described(at_ms * MS, from, fresh, events)
    }

    #[test]
    fn a_restart_with_a_new_offset_holds_asks_and_reanchors_once() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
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
        let actions = described(&mut r, 5_000, sap(new), &mut events);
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

    /// ST 2022-7, two legs sent from two addresses: the announcement
    /// comes from leg A's address while leg B's copies are the ones
    /// played. Told both legs' senders, it re-anchors; not told, it would
    /// wait for an announcement from leg B's address, which never comes.
    #[test]
    fn a_restart_reanchors_from_either_legs_sender() {
        const LEG_B: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 6));
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        for told in [true, false] {
            let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
            let mut events = Vec::new();
            run(&mut r, 0, 2_000, Some(53), 0, &mut events);
            if told {
                r.set_senders(&[Some(SENDER), Some(LEG_B)]);
            }
            r.restarted(2_000 * MS, RestartKind::NewSequence, &mut events);
            // Leg B's copies come first from here.
            let mut actions = Vec::new();
            for t in 2_000..5_000 {
                actions.extend(r.packet(
                    t * MS,
                    Some(HALF_DAY.wrapping_add(53)),
                    0,
                    Some(LEG_B),
                    &mut events,
                ));
            }
            assert!(r.holding());
            assert_eq!(r.vouched(SENDER).is_ok(), told);
            assert!(r.vouched(LEG_B).is_ok());
            assert!(r.vouched(STRANGER).is_err());
            let actions = described(&mut r, 5_000, sap(new), &mut events);
            if told {
                assert_eq!(actions, [Action::Reanchor(new)]);
            } else {
                assert!(actions.is_empty(), "{actions:?}");
                assert!(r.holding());
            }
        }
    }

    #[test]
    fn with_no_new_description_it_holds_and_asks_no_more() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        let actions = run(&mut r, 1_000, 2_000, Some(HALF_DAY), 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        // An announcement that says the same: said once, then nothing,
        // however many repeats come.
        let mut later = Vec::new();
        for s in 0..50 {
            later.extend(described(&mut r, 3_000 + s * 1_000, sap(1000), &mut events));
        }
        later.extend(run(&mut r, 53_000, 5_000, Some(HALF_DAY), 0, &mut events));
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
        let mut fixed = Reanchoring::new(&stream(1000), SourceKind::Fixed, BEHIND);
        let mut said = Vec::new();
        assert!(fixed
            .restarted(0, RestartKind::NewSsrc, &mut said)
            .is_empty());
        let actions = run(&mut fixed, 0, 5_000, Some(HALF_DAY), 0, &mut said);
        assert_eq!(actions, [Action::Hold(1000)]);
        assert_eq!(said.last(), Some(&ReceiveEvent::NoFreshDescription));
    }

    #[test]
    fn a_long_wait_is_said_once_a_minute_and_plainly_after_five() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(HALF_DAY), 0, &mut events);
        assert!(r.holding());
        events.clear();
        // Held from 1 s; ten minutes of ticks every 100 ms.
        let mut asked = 0;
        for t in (2_000..602_000).step_by(100) {
            asked += r.tick(t * MS, &mut events).len();
        }
        let waits: Vec<i64> = events
            .iter()
            .filter_map(|e| match e {
                ReceiveEvent::StillWaiting { waited_ns, .. } => Some(waited_ns / 1_000_000_000),
                _ => None,
            })
            .collect();
        // At 1, 2, 3 and 4 minutes; at 5 the plain word; then a minute
        // apart again.
        assert_eq!(waits, [60, 120, 180, 240, 360, 420, 480, 540, 600]);
        let gave_up = events
            .iter()
            .position(|e| {
                *e == ReceiveEvent::GaveUpWaiting {
                    from: SourceKind::Sap,
                }
            })
            .unwrap();
        assert_eq!(gave_up, 4);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ReceiveEvent::GaveUpWaiting { .. }))
                .count(),
            1
        );
        assert_eq!(asked, 9, "asked again with each line");
        assert!(r.holding(), "still held: nothing is picked up by name");
        assert!(events[gave_up].to_string().contains("new identity"));
    }

    const SAID: &str = "protected (SRTP): this build cannot read it";

    fn protected(
        r: &mut Reanchoring,
        at_ms: i64,
        from: Option<IpAddr>,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        r.described_protected(at_ms * MS, from, SAID.to_string(), events)
    }

    #[test]
    fn a_description_that_turned_protected_silences_a_playing_stream_and_it_resumes() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 3_000, Some(53), 0, &mut events);
        events.clear();
        // From the sender: silent at once, said once, not ended.
        let actions = protected(&mut r, 3_000, Some(SENDER), &mut events);
        assert_eq!(actions, [Action::Hold(1000)], "{actions:?}");
        assert!(matches!(
            events.as_slice(),
            [ReceiveEvent::DescriptionRefused { reason }] if reason.contains("protected (SRTP)")
        ));
        // Said again, and packets arriving, change nothing: silent, said once.
        assert!(protected(&mut r, 3_500, Some(SENDER), &mut events).is_empty());
        assert!(run(&mut r, 3_000, 1_000, Some(53), 0, &mut events).is_empty());
        assert!(r
            .tick(4_000 * MS, &mut events)
            .iter()
            .all(|a| *a != Action::Reanchor(1000)));
        assert_eq!(events.len(), 1, "{events:?}");
        // A readable description from the sender: playing again.
        let actions = described(&mut r, 4_100, sap(1000), &mut events);
        assert_eq!(actions, [Action::Reanchor(1000)]);
        assert!(run(&mut r, 4_100, 1_000, Some(53), 0, &mut events).is_empty());
    }

    #[test]
    fn a_protected_description_ends_the_stream_only_when_it_fails_or_stays_too_long() {
        let said = |actions: &[Action]| matches!(actions, [Action::End(reason)] if reason.contains("protected (SRTP)"));
        // The stream stops after it was silenced: seen to fail, ends.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 3_000, Some(53), 0, &mut events);
        protected(&mut r, 3_000, Some(SENDER), &mut events);
        assert!(!said(&r.tick(3_500 * MS, &mut events)));
        let actions = r.tick(5_000 * MS, &mut events);
        assert!(said(&actions), "{actions:?}");
        // Already stopped when it is heard: ends at once.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 3_000, Some(53), 0, &mut events);
        assert!(said(&protected(&mut r, 6_000, Some(SENDER), &mut events)));
        // Still protected, packets still arriving, after the time a
        // description is kept: ends.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 3_000, Some(53), 0, &mut events);
        protected(&mut r, 3_000, Some(SENDER), &mut events);
        let late = 3_000 + STOPPED_DESCRIPTION_KEPT_NS / MS;
        let mut actions = Vec::new();
        for at in (3_000..late).step_by(1_000) {
            run(&mut r, at, 1_000, Some(53), 0, &mut events);
            actions.extend(r.tick((at + 999) * MS, &mut events));
        }
        assert!(
            !actions.iter().any(|a| matches!(a, Action::End(_))),
            "{actions:?}"
        );
        run(&mut r, late, 1_000, Some(53), 0, &mut events);
        let actions = r.tick((late + 999) * MS, &mut events);
        assert!(said(&actions), "{actions:?}");
    }

    #[test]
    fn a_protected_description_not_vouched_for_does_nothing() {
        let mut events = Vec::new();
        // No packet yet: the sender is not known.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        assert!(protected(&mut r, 0, Some(SENDER), &mut events).is_empty());
        // From another address than the packets'.
        run(&mut r, 0, 3_000, Some(53), 0, &mut events);
        events.clear();
        let elsewhere = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 99));
        assert!(protected(&mut r, 3_000, Some(elsewhere), &mut events).is_empty());
        assert!(matches!(
            events.as_slice(),
            [ReceiveEvent::AnnouncementFromElsewhere { .. }]
        ));
        assert!(run(&mut r, 3_000, 1_000, Some(53), 0, &mut events).is_empty());
    }

    /// Where refusing protected streams meets following sources: a
    /// protected description passes the one test of origin first, counted
    /// with any other announcement from elsewhere; from the sender it
    /// silences, and the sources it names are not offered for a new join.
    #[test]
    fn a_protected_description_is_tested_for_origin_first_and_changes_no_sources() {
        use crate::redescribe::{from_announcement, sources_offered, Unreadable};
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 3_000, Some(53), 0, &mut events);
        events.clear();
        // From another address than the packets': a readable description
        // and a protected one are counted alike, in one count said at most
        // once a minute; neither silences the stream.
        assert!(described(
            &mut r,
            3_000,
            (Some(STRANGER), Ok(stream(1000))),
            &mut events
        )
        .is_empty());
        assert!(protected(&mut r, 3_100, Some(STRANGER), &mut events).is_empty());
        let later = 3_100 + REPORT_GAP_NS / MS;
        assert!(run(&mut r, 3_000, later - 3_000, Some(53), 0, &mut events).is_empty());
        assert!(protected(&mut r, later, Some(STRANGER), &mut events).is_empty());
        let counts: Vec<u64> = events
            .iter()
            .map(|e| match e {
                ReceiveEvent::AnnouncementFromElsewhere {
                    from: STRANGER,
                    sender: SENDER,
                    count,
                } => *count,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(counts, [1, 2]);
        assert!(r.protected_since_ns.is_none());
        events.clear();
        // From the sender, protected and naming another source: silent at
        // once, and no source is offered, so the join stays as it is.
        let mut moved = stream(1000);
        moved.source = Some(Ipv4Addr::new(192, 0, 2, 77));
        let readable = moved.to_sdp();
        let secure = readable.replace("RTP/AVP", "RTP/SAVP");
        let heard = |text: &str| {
            let packet = crate::proto::sap::write(
                false,
                crate::proto::sap::id_hash(text),
                Ipv4Addr::new(192, 0, 2, 5),
                text,
            );
            from_announcement(&packet, SENDER, 7, &stream(1000)).unwrap()
        };
        // The readable one would be followed (the test's control).
        let (text, found) = heard(&readable);
        assert_eq!(
            sources_offered(&text, &found, &Default::default()),
            Some(vec![Ipv4Addr::new(192, 0, 2, 77)])
        );
        let (text, found) = heard(&secure);
        assert_eq!(sources_offered(&text, &found, &Default::default()), None);
        let Err(Unreadable::Protected(said)) = found else {
            panic!("{found:?}")
        };
        let actions = r.described_protected(later * MS + MS, Some(SENDER), said, &mut events);
        assert_eq!(actions, [Action::Hold(1000)], "{actions:?}");
        assert!(matches!(
            events.as_slice(),
            [ReceiveEvent::DescriptionRefused { reason }] if reason.contains("protected (SRTP)")
        ));
    }

    #[test]
    fn a_description_in_another_format_ends_the_session_only_when_the_stream_fails_the_old() {
        let mut wider = stream(5000);
        wider.channels = 8;
        // Held: ends.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(HALF_DAY), 0, &mut events);
        let actions = r.described(2_000 * MS, None, Ok(wider.clone()), &mut events);
        assert!(
            matches!(actions.as_slice(), [Action::End(reason)] if reason.contains("channels 2 → 8")),
            "{actions:?}"
        );
        assert!(matches!(
            events.last(),
            Some(ReceiveEvent::DescriptionRefused { .. })
        ));
        // Just restarted, its packets still taken: said, ignored.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        run(&mut r, 1_000, 29_000, Some(53), 0, &mut events);
        events.clear();
        let actions = r.described(30_000 * MS, Some(SENDER), Ok(wider.clone()), &mut events);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            events,
            [ReceiveEvent::ChangeIgnored {
                what: "channels 2 → 8".to_string()
            }]
        );
        // Its packets now refused, as they would be in another format,
        // so none taken: still ignored before a second has passed; then
        // the stream has stopped, the description is asked for once, and
        // it ends.
        assert!(r.tick(30_900 * MS, &mut events).is_empty());
        let actions = r.described(30_900 * MS, Some(SENDER), Ok(wider.clone()), &mut events);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(r.tick(31_000 * MS, &mut events), [Action::Request]);
        let actions = r.described(31_000 * MS, Some(SENDER), Ok(wider.clone()), &mut events);
        assert!(
            matches!(actions.as_slice(), [Action::End(reason)] if reason.contains("channels 2 → 8")),
            "{actions:?}"
        );
        // Packets still taken (whatever else is refused among them): not
        // enough.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        let actions = r.described(2_000 * MS, Some(SENDER), Ok(wider.clone()), &mut events);
        assert!(actions.is_empty(), "{actions:?}");
        // A stream that stopped: the description asked for once, and it
        // ends.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        assert!(r.tick(1_500 * MS, &mut events).is_empty());
        assert_eq!(r.tick(2_000 * MS, &mut events), [Action::Request]);
        assert!(r.tick(9_000 * MS, &mut events).is_empty());
        let actions = r.described(5_000 * MS, Some(SENDER), Ok(wider), &mut events);
        assert!(
            matches!(actions.as_slice(), [Action::End(_)]),
            "{actions:?}"
        );
    }

    /// A sender that stops for a second every two: its description is
    /// asked for at most once in [`REQUEST_GAP_NS`], however often it
    /// stops, and a stop not asked about for that is asked about once due.
    #[test]
    fn a_sender_that_keeps_stopping_is_asked_for_its_description_at_most_once_in_the_gap() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        let mut asked = Vec::new();
        for stop in 0..3 {
            let from = stop * 2_000;
            asked.extend(run(&mut r, from, 1_000, Some(53), 0, &mut events));
            for at in (from + 1_000..=from + 2_000).step_by(100) {
                for action in r.tick(at * MS, &mut events) {
                    asked.push(action);
                }
            }
        }
        // Three stops in 6 s, the first asked about at 2 s.
        assert_eq!(asked, [Action::Request], "{events:?}");
        // The third, still stopped, once 5 s have passed since: asked once.
        assert_eq!(r.tick(7_000 * MS, &mut events), [Action::Request]);
        assert!(r.tick(8_000 * MS, &mut events).is_empty());
        assert!(r.tick(20_000 * MS, &mut events).is_empty());
    }

    /// The reviewer's second case: the receiver refuses a packet of the
    /// wrong payload type or size before it looks at who sent it, so a
    /// run of refused packets can come from anyone, between two of the
    /// sender's. They are not told here at all: a forged format change
    /// while the sender's own packets are taken is said and ignored.
    #[test]
    fn a_burst_of_refused_packets_from_anyone_lets_no_forged_format_end_the_stream() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        events.clear();
        let mut l16 = stream(1000);
        l16.encoding = Encoding::L16;
        let actions = r.described(1_000 * MS, Some(SENDER), Ok(l16), &mut events);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            events,
            [ReceiveEvent::ChangeIgnored {
                what: "encoding L24 → L16".to_string()
            }]
        );
        assert!(run(&mut r, 1_000, 1_000, Some(53), 0, &mut events).is_empty());
    }

    /// The reviewer's case: one forged RTP packet with the stream's SSRC
    /// and a sequence that does not follow counts as a restart; in the
    /// minute after, announcements forged from the sender's address that
    /// would end the session or shift its playout are said and ignored,
    /// since the stream's own packets still fit what is played by.
    #[test]
    fn a_forged_restart_lets_no_forged_announcement_end_or_shift_the_stream() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        let mut actions = run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        actions.extend(r.restarted(1_000 * MS, RestartKind::NewSequence, &mut events));
        assert_eq!(actions, [Action::Request]);
        actions.clear();
        actions.extend(run(&mut r, 1_000, 1_000, Some(53), 0, &mut events));
        events.clear();
        // Would end it: another encoding.
        let mut l16 = stream(1000);
        l16.encoding = Encoding::L16;
        actions.extend(r.described(2_000 * MS, Some(SENDER), Ok(l16), &mut events));
        // Would shift it: an offset at which the newest transit is
        // nearer nought than at the old.
        actions.extend(described(&mut r, 2_001, sap(1000 - 100), &mut events));
        // And the genuine packets go on for over the minute.
        actions.extend(run(&mut r, 2_001, 70_000, Some(53), 0, &mut events));
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            events,
            [
                ReceiveEvent::ChangeIgnored {
                    what: "encoding L24 → L16".to_string()
                },
                ReceiveEvent::DescriptionChanged {
                    from: 1000,
                    to: 900
                },
                ReceiveEvent::ChangeNotYetFollowed { to: 900 },
            ]
        );
        assert!(!r.holding());
        assert_eq!(r.offset(), 1000);
    }

    /// A forged announcement, from the sender's address or not, of a
    /// stream that plays well and did not restart: said at most once a
    /// minute, and otherwise ignored.
    #[test]
    fn a_forged_description_while_playing_is_said_and_ignored() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        let mut l16 = stream(1000);
        l16.encoding = Encoding::L16;
        let mut actions = Vec::new();
        for s in 0..30 {
            run(&mut r, 1_000 + s * 1_000, 1_000, Some(53), 0, &mut events);
            actions.extend(r.described(
                (2_000 + s * 1_000) * MS,
                Some(SENDER),
                Ok(l16.clone()),
                &mut events,
            ));
            actions.extend(described(
                &mut r,
                2_000 + s * 1_000,
                sap(999_999),
                &mut events,
            ));
        }
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            events,
            [ReceiveEvent::ChangeIgnored {
                what: "encoding L24 → L16".to_string()
            }],
            "one line a minute"
        );
        // Nothing was kept: a restart and impossible timestamps later, the
        // forged offset is not taken.
        events.clear();
        run(&mut r, 31_000, 1_000, Some(53), 0, &mut events);
        r.restarted(32_000 * MS, RestartKind::NewSsrc, &mut events);
        let actions = run(&mut r, 32_000, 2_000, Some(53 - 998_999), 0, &mut events);
        assert_eq!(actions[0], Action::Hold(1000));
        // And an announcement from another address is not acted on even
        // while held.
        events.clear();
        let actions = r.described(
            35_000 * MS,
            Some(STRANGER),
            Ok(stream(999_999)),
            &mut events,
        );
        assert!(actions.is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::AnnouncementFromElsewhere {
                from: STRANGER,
                sender: SENDER,
                count: 1
            }]
        );
        assert!(r.holding());
        // From the sender it is.
        let actions = described(&mut r, 36_000, sap(999_999), &mut events);
        assert_eq!(actions, [Action::Reanchor(999_999)]);
    }

    #[test]
    fn a_clock_of_another_kind_is_waited_out_and_a_domain_change_ends() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        run(&mut r, 1_000, 2_000, Some(HALF_DAY), 0, &mut events);
        assert!(r.holding());
        events.clear();
        // Just rebooted, the device names its own clock, then PTP
        // traceable, before it locks.
        for (at, clock) in [(3_000, RefClock::Local), (4_000, RefClock::PtpTraceable)] {
            let mut early = stream(new);
            early.ref_clock = clock;
            let actions = r.described(at * MS, Some(SENDER), Ok(early), &mut events);
            assert!(actions.is_empty(), "{actions:?}");
        }
        assert_eq!(
            events,
            [ReceiveEvent::ClockReferenceChanged {
                now: RefClock::Local.to_string()
            }]
        );
        assert!(r.holding());
        // Locked, it names our clock again: taken.
        let actions = described(&mut r, 5_000, sap(new), &mut events);
        assert_eq!(actions, [Action::Reanchor(new)]);
        assert!(events[0]
            .to_string()
            .contains("waiting for it to name our PTP clock"));
        // Another PTP domain ends it.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 2_000, Some(HALF_DAY), 0, &mut events);
        let mut other = stream(new);
        other.ref_clock = RefClock::Ptp {
            grandmaster: ClockIdentity([1; 8]),
            domain: 3,
        };
        let actions = r.described(3_000 * MS, Some(SENDER), Ok(other), &mut events);
        assert!(
            matches!(actions.as_slice(), [Action::End(reason)] if reason.contains("PTP domain 0 → 3"))
        );
    }

    #[test]
    fn relocks_and_steps_alone_ask_for_nothing() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp, BEHIND);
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
            actions.extend(r.tick((cycle * 700 + 700) * MS, &mut events));
        }
        assert!(actions.is_empty(), "{actions:?}");
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn restarts_ask_at_most_once_in_five_seconds() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp, BEHIND);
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
    fn a_changed_offset_heard_after_a_restart_waits_until_the_stream_follows_it_for_a_minute() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        // Announced before the stream's timestamps move to it.
        let actions = described(&mut r, 1_000, sap(1000 + 480_000), &mut events);
        assert!(actions.is_empty());
        assert_eq!(
            events.last(),
            Some(&ReceiveEvent::ChangeNotYetFollowed { to: 481_000 })
        );
        // They move to it: 10 s early by the old offset, and the offset
        // kept is taken without asking.
        let actions = run(&mut r, 1_000, 2_000, Some(53 - 480_000), 0, &mut events);
        assert_eq!(actions, [Action::Reanchor(481_000)]);
        // A stream that already follows it takes it at once.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 100, Some(53), 0, &mut events);
        r.restarted(100 * MS, RestartKind::NewSsrc, &mut events);
        run(&mut r, 100, 100, Some(53 - 480_000), 0, &mut events);
        let actions = described(&mut r, 1_000, sap(481_000), &mut events);
        assert_eq!(actions, [Action::Reanchor(481_000)]);
        // Kept no longer than a minute.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        described(&mut r, 1_000, sap(481_000), &mut events);
        run(&mut r, 1_000, 60_500, Some(53), 0, &mut events);
        r.tick(62_000 * MS, &mut events);
        let actions = run(&mut r, 62_000, 2_000, Some(53 - 480_000), 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
    }

    #[test]
    fn after_a_sleep_a_sender_that_carried_on_plays_again_at_once() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        events.clear();
        r.resumed(2_000 * MS, 1, 30_000 * MS, &mut events);
        assert_eq!(r.resuming(), Some(1));
        // No clock yet after it (the session gives no transit until the
        // PTP service has acted on the sleep): nothing.
        assert!(run(&mut r, 2_000, 900, None, 0, &mut events).is_empty());
        // A clock again: 8 packets that agree settle it.
        let actions = run(&mut r, 2_900, 20, Some(53), 1, &mut events);
        assert_eq!(actions, [Action::Checked(1), Action::Reanchor(1000)]);
        assert_eq!(r.resuming(), None);
        assert_eq!(
            events,
            [
                ReceiveEvent::Slept {
                    slept_ns: 30_000 * MS
                },
                ReceiveEvent::CheckedAfterSleep { held_ns: 907 * MS },
            ]
        );
        assert!(events[1].to_string().contains("playing again after 0.9 s"));
        // Then judged as ever: nothing more.
        assert!(run(&mut r, 2_920, 3_000, Some(53), 1, &mut events).is_empty());
    }

    #[test]
    fn after_a_sleep_a_sender_restarted_on_a_new_offset_is_held_and_asked_for_at_once() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        r.resumed(2_000 * MS, 1, 30_000 * MS, &mut events);
        events.clear();
        // Not a restart by itself: nothing asked yet.
        assert!(run(&mut r, 2_000, 500, None, 0, &mut events).is_empty());
        let actions = run(&mut r, 2_500, 8, Some(HALF_DAY), 1, &mut events);
        assert_eq!(
            actions,
            [Action::Checked(1), Action::Hold(1000), Action::Request],
            "held and asked within 8 packets, not a second"
        );
        assert!(r.holding());
        // Its new offset, announced: taken, as on a restart.
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        let actions = described(&mut r, 3_000, sap(new), &mut events);
        assert_eq!(actions, [Action::Reanchor(new)]);
        // No packet at all to check by: playing again after 10 s.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        r.resumed(1_000 * MS, 4, 5 * MS, &mut events);
        assert!(r.tick(10_000 * MS, &mut events).is_empty());
        assert_eq!(
            r.tick(11_000 * MS, &mut events),
            [Action::Checked(4), Action::Reanchor(1000)]
        );
    }

    #[test]
    fn a_sleep_while_held_keeps_the_hold_as_it_was() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(HALF_DAY), 0, &mut events);
        assert!(r.holding());
        events.clear();
        r.resumed(30_000 * MS, 1, 10_000 * MS, &mut events);
        let actions = run(&mut r, 30_000, 8, Some(HALF_DAY), 1, &mut events);
        assert_eq!(actions, [Action::Checked(1), Action::Hold(1000)]);
        assert_eq!(
            events,
            [ReceiveEvent::Slept {
                slept_ns: 10_000 * MS
            }]
        );
        // Held from 1 s as before: the minute's line at 61 s, not 90.
        events.clear();
        for t in (31_000..62_000).step_by(100) {
            r.tick(t * MS, &mut events);
        }
        assert_eq!(
            events,
            [ReceiveEvent::StillWaiting {
                waited_ns: 60_000 * MS,
                from: SourceKind::Sap
            }]
        );
    }

    #[test]
    fn an_anchor_watching_sleeps_holds_its_readers_until_checked_after_one() {
        static RECORD: SleepMonitor = SleepMonitor::new();
        RECORD.poll();
        let cursor = RECORD.cursor();
        let mut writer = AnchorWriter::watching(7, &cursor);
        let anchor = writer.reader();
        assert!(!anchor.asleep(&anchor.read()));
        RECORD.fake_sleep_for_test(5_000 * MS);
        assert!(anchor.asleep(&anchor.read()), "asleep from the sleep on");
        writer.checked(cursor.seen());
        writer.reanchor(7);
        assert!(anchor.asleep(&anchor.read()), "checked before the sleep");
        writer.checked(RECORD.sleeps());
        writer.reanchor(7);
        assert!(!anchor.asleep(&anchor.read()));
        assert_eq!(anchor.read().epoch, 2);
        // One watching nothing never is.
        let plain = AnchorWriter::new(7).reader();
        assert!(!plain.asleep(&plain.read()));
        // The count compares wrapping.
        assert!(unchecked(SLEEPS_MASK as u64 + 1, SLEEPS_MASK));
        assert!(!unchecked(3, 3));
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
            transit_ns: -42_000_000_000_000
        }
        .to_string()
        .contains("-42000.000 s"));
        assert_eq!(
            ReceiveEvent::AnnouncementFromElsewhere {
                from: STRANGER,
                sender: SENDER,
                count: 3
            }
            .to_string(),
            "3 announcements of the stream came from 192.0.2.66, not from its sender \
             192.0.2.5: ignored."
        );
        assert_eq!(
            ReceiveEvent::StillWaiting {
                waited_ns: 120 * 1_000_000_000,
                from: SourceKind::Rtsp
            }
            .to_string(),
            "Still silent after 120 s, waiting for the device to describe the stream as it \
             now sends it."
        );
    }

    /// A device power-cycled: its stream stops, it announces its new
    /// offset while stopped, and its packets return with a new identity,
    /// stamped by the new offset. The description heard while stopped is
    /// kept and taken on the first packet back that follows it.
    #[test]
    fn a_description_heard_while_stopped_is_taken_when_the_packets_return_following_it() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        assert!(run(&mut r, 0, 2_000, Some(53), 0, &mut events).is_empty());
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        // Stopped for 5 s: heard, kept, nothing done yet.
        assert!(described(&mut r, 7_000, sap(new), &mut events).is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::DescriptionKeptWhileStopped {
                from: 1000,
                to: new
            }]
        );
        events.clear();
        // Back 3 s later, as a new sender, half a day out at the old offset.
        assert_eq!(
            r.restarted(10_000 * MS, RestartKind::NewSsrc, &mut events),
            [Action::Request]
        );
        let actions = run(
            &mut r,
            10_000,
            1,
            Some(HALF_DAY.wrapping_add(53)),
            0,
            &mut events,
        );
        assert_eq!(actions, [Action::Reanchor(new)]);
        assert_eq!(r.offset(), new);
        // Then it plays on, never held.
        assert!(run(&mut r, 10_001, 3_000, Some(53), 0, &mut events).is_empty());
        assert!(!r.holding());
        assert_eq!(
            &events[1..],
            [
                ReceiveEvent::DescriptionChanged {
                    from: 1000,
                    to: new
                },
                ReceiveEvent::ReanchoredOnReturn { offset: new },
            ]
        );
    }

    /// The packets that return agree with the description played by: the
    /// one heard while stopped is dropped, and is not taken later either.
    /// So a forged announcement heard during a stop cannot move the stream
    /// once its own packets are back.
    #[test]
    fn a_description_heard_while_stopped_is_dropped_when_the_packets_return_agreeing_with_the_old()
    {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        let forged = 1000u32.wrapping_sub(HALF_DAY as u32);
        assert!(described(&mut r, 7_000, sap(forged), &mut events).is_empty());
        let mut actions = run(&mut r, 10_000, 3_000, Some(53), 0, &mut events);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(r.offset(), 1000);
        // Later the timestamps turn impossible, and would fit the forged
        // offset: held and asked, not moved to it.
        actions.extend(run(
            &mut r,
            13_000,
            3_000,
            Some(HALF_DAY.wrapping_add(53)),
            0,
            &mut events,
        ));
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        assert_eq!(r.offset(), 1000);
    }

    /// Kept at most [`STOPPED_DESCRIPTION_KEPT_NS`]; and while the stream
    /// plays, a changed description is not kept this way at all.
    #[test]
    fn a_description_heard_while_stopped_is_kept_for_two_minutes_and_not_while_playing() {
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        let impossible = Some(HALF_DAY.wrapping_add(53));
        // Too old when the packets return: held and asked, as before.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        described(&mut r, 7_000, sap(new), &mut events);
        let back = 7_000 + STOPPED_DESCRIPTION_KEPT_NS / MS + 1;
        let actions = run(&mut r, back, 2_000, impossible, 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        // Heard while it plays: ignored, and nothing kept for a stop after.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        assert!(described(&mut r, 1_999, sap(new), &mut events).is_empty());
        let actions = run(&mut r, 10_000, 2_000, impossible, 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        // The newest wins: one heard after it with the old offset clears it.
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        described(&mut r, 7_000, sap(new), &mut events);
        described(&mut r, 8_000, sap(1000), &mut events);
        let actions = run(&mut r, 10_000, 2_000, impossible, 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
    }

    /// Repeated announcements while stopped are said once; a stop of only
    /// a second arms the slot, and the stream's own packets returning on
    /// the old offset drop it: no re-anchor, no hold.
    #[test]
    fn a_short_stop_arms_the_slot_and_the_stream_returning_on_the_old_offset_drops_it() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        // 1 s after the last packet: stopped.
        for at in [3_000, 3_100, 3_200] {
            assert!(described(&mut r, at, sap(new), &mut events).is_empty());
        }
        assert_eq!(
            events,
            [ReceiveEvent::DescriptionKeptWhileStopped {
                from: 1000,
                to: new
            }],
            "said once"
        );
        let actions = run(&mut r, 3_300, 3_000, Some(53), 0, &mut events);
        assert!(actions.is_empty(), "{actions:?}");
        assert!(!r.holding());
        assert_eq!(r.offset(), 1000);
        assert_eq!(r.stopped_pending, None);
    }

    /// One packet back that follows the kept offset is enough to take it
    /// (the one-packet rule: the stream was stopped, nothing plays to be
    /// moved). If the packets after it follow the old offset after all,
    /// the watch finds them impossible at the new one: held, and the
    /// description asked for, as for any verdict (read at the new offset,
    /// their timestamps are half a day off and read as silence meanwhile).
    #[test]
    fn one_packet_takes_the_kept_offset_and_disagreeing_packets_after_it_hold() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        let new = 1000u32.wrapping_sub(HALF_DAY as u32);
        described(&mut r, 7_000, sap(new), &mut events);
        let actions = run(
            &mut r,
            10_000,
            1,
            Some(HALF_DAY.wrapping_add(53)),
            0,
            &mut events,
        );
        assert_eq!(actions, [Action::Reanchor(new)]);
        // Genuine packets on the old offset, as read at the new one.
        let actions = run(
            &mut r,
            10_001,
            3_000,
            Some(53i32.wrapping_sub(HALF_DAY)),
            0,
            &mut events,
        );
        assert_eq!(actions, [Action::Hold(new), Action::Request]);
        assert!(r.holding());
    }

    /// A description saying `mediaclk:sender` (no offset), from the sender.
    fn sender_clocked(
        r: &mut Reanchoring,
        at_ms: i64,
        from: IpAddr,
        events: &mut Vec<ReceiveEvent>,
    ) -> Vec<Action> {
        let mut fresh = stream(0);
        fresh.media_clock_offset = None;
        r.described_clocked(
            at_ms * MS,
            Some(from),
            Ok(fresh),
            MediaClockKind::Sender,
            events,
        )
    }

    #[test]
    fn a_description_turned_sender_clocked_after_a_restart_retimes_from_arrival() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        assert!(run(&mut r, 0, 2_000, Some(53), 0, &mut events).is_empty());
        // Playing well, no restart: said, not taken, however often heard.
        assert!(sender_clocked(&mut r, 2_000, SENDER, &mut events).is_empty());
        assert!(sender_clocked(&mut r, 2_500, SENDER, &mut events).is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::ChangeIgnored {
                what: "media clock direct=1000 → sender".into()
            }]
        );
        events.clear();
        // After a restart, from elsewhere: not taken.
        r.restarted(3_000 * MS, RestartKind::NewSsrc, &mut events);
        assert!(sender_clocked(&mut r, 3_100, STRANGER, &mut events).is_empty());
        assert!(!r.arrival());
        // From the sender, after a restart, but its packets still follow
        // PTP (a forged restart and announcement would look so): not
        // taken (and not said again within the minute).
        events.clear();
        run(&mut r, 3_100, 50, Some(60), 0, &mut events);
        assert!(sender_clocked(&mut r, 3_150, SENDER, &mut events).is_empty());
        assert!(!r.arrival());
        assert!(events.is_empty(), "{events:?}");
        // Its newest packets no longer follow PTP (before any verdict):
        // re-anchored on its packets' arrival at once.
        events.clear();
        run(&mut r, 3_150, 50, Some(HALF_DAY), 0, &mut events);
        assert!(!r.holding());
        let actions = sender_clocked(&mut r, 3_200, SENDER, &mut events);
        assert_eq!(
            actions,
            [Action::Retime(Retime::Arrival(Why::SenderMediaClock))]
        );
        assert!(r.arrival());
        assert_eq!(
            events,
            [
                ReceiveEvent::MediaClockChanged {
                    from: MediaClockKind::Direct { offset: 1000 },
                    to: MediaClockKind::Sender
                },
                ReceiveEvent::RetimedFromPackets {
                    kind: MediaClockKind::Sender
                },
            ]
        );
        // From here no transit is judged, however far out: never held.
        events.clear();
        let actions = run(&mut r, 3_300, 5_000, Some(HALF_DAY), 0, &mut events);
        assert!(
            actions.is_empty() && events.is_empty(),
            "{actions:?} {events:?}"
        );
        assert!(!r.holding());
        // The same description again changes nothing.
        assert!(sender_clocked(&mut r, 8_400, SENDER, &mut events).is_empty());
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_held_stream_whose_description_turned_sender_clocked_plays_from_arrival() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Rtsp, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, Some(53), 0, &mut events);
        // Its timestamps drift off PTP: held, the device asked.
        let actions = run(&mut r, 1_000, 2_000, Some(HALF_DAY), 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
        // The device itself answers (no announcing address).
        let mut fresh = stream(0);
        fresh.media_clock_offset = None;
        events.clear();
        let actions = r.described_clocked(
            3_000 * MS,
            None,
            Ok(fresh),
            MediaClockKind::Sender,
            &mut events,
        );
        assert_eq!(
            actions,
            [Action::Retime(Retime::Arrival(Why::SenderMediaClock))]
        );
        assert!(!r.holding());
        assert_eq!(
            events.last(),
            Some(&ReceiveEvent::RetimedFromPackets {
                kind: MediaClockKind::Sender
            })
        );
    }

    #[test]
    fn a_sender_clocked_stream_turned_direct_is_timed_by_ptp_only_with_a_ptp_time() {
        let mut started = stream(0);
        started.media_clock_offset = None;
        let mut r = Reanchoring::new_clocked(
            &started,
            MediaClockKind::Sender,
            true,
            SourceKind::Sap,
            BEHIND,
        );
        let mut events = Vec::new();
        // Played from arrival, each packet's transit by PTP at offset 0 is
        // given: here the sender's media clock is 777 off PTP.
        let by_ptp = Some(53 - 777);
        assert!(run(&mut r, 0, 2_000, by_ptp, 0, &mut events).is_empty());
        r.restarted(2_000 * MS, RestartKind::NewSsrc, &mut events);
        events.clear();
        let direct = |r: &mut Reanchoring, at_ms: i64, events: &mut Vec<ReceiveEvent>| {
            r.described_clocked(
                at_ms * MS,
                Some(SENDER),
                Ok(stream(777)),
                MediaClockKind::Direct { offset: 777 },
                events,
            )
        };
        // No PTP time: kept on arrival, said once.
        assert!(direct(&mut r, 2_100, &mut events).is_empty());
        assert!(direct(&mut r, 2_200, &mut events).is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::KeptOnArrival {
                why: "this receiver has no PTP lock it trusts for it".into()
            }]
        );
        assert!(r.arrival());
        // With one, but packets that do not follow the new offset (a
        // forged announcement): kept on arrival.
        r.set_ptp_ready(true);
        let mut forged = Reanchoring::new_clocked(
            &started,
            MediaClockKind::Sender,
            true,
            SourceKind::Sap,
            BEHIND,
        );
        forged.set_ptp_ready(true);
        let mut said = Vec::new();
        run(&mut forged, 0, 100, Some(HALF_DAY), 0, &mut said);
        forged.restarted(100 * MS, RestartKind::NewSsrc, &mut said);
        said.clear();
        assert!(direct(&mut forged, 200, &mut said).is_empty());
        assert_eq!(
            said,
            [ReceiveEvent::KeptOnArrival {
                why: "its packets do not follow PTP at offset 777".into()
            }]
        );
        // Packets that follow it: timed by PTP at the new offset, judged
        // as ever.
        events.clear();
        let actions = direct(&mut r, 2_300, &mut events);
        assert_eq!(actions, [Action::Retime(Retime::Ptp(777))]);
        assert!(!r.arrival());
        assert_eq!(
            events,
            [
                ReceiveEvent::MediaClockChanged {
                    from: MediaClockKind::Sender,
                    to: MediaClockKind::Direct { offset: 777 }
                },
                ReceiveEvent::RetimedByPtp { offset: 777 },
            ]
        );
        let actions = run(&mut r, 2_400, 2_000, Some(HALF_DAY), 0, &mut events);
        assert_eq!(actions, [Action::Hold(777), Action::Request]);
    }

    /// A stream played by PTP at offset 1000 whose sync failed (`ppm`):
    /// retimed or only said.
    fn sync_failed(retime: bool) -> (Reanchoring, Vec<Action>, Vec<ReceiveEvent>) {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        assert!(run(&mut r, 0, 2_000, Some(53), 0, &mut events).is_empty());
        let actions = r.sync_failed(-48.5, retime, &mut events);
        (r, actions, events)
    }

    #[test]
    fn a_sync_failure_retimes_from_arrival_and_is_said() {
        let (r, actions, events) = sync_failed(true);
        assert_eq!(
            actions,
            [Action::Retime(Retime::Arrival(Why::SyncFailure {
                ppm: -48.5
            }))]
        );
        assert_eq!(
            events,
            [ReceiveEvent::SyncFailure {
                ppm: -48.5,
                retimed: true
            }]
        );
        assert!(r.arrival());
        assert_eq!(
            events[0].to_string(),
            "Sync failure: the sender's clock runs -48.5 ppm from this network's PTP time; \
             played from its own packets from here, until its description changes"
        );
    }

    #[test]
    fn a_sync_failure_only_reported_leaves_the_stream_on_ptp() {
        let (r, actions, events) = sync_failed(false);
        assert!(actions.is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::SyncFailure {
                ppm: -48.5,
                retimed: false
            }]
        );
        assert!(!r.arrival());
        assert!(events[0]
            .to_string()
            .ends_with("still played by PTP, as asked"));
    }

    #[test]
    fn after_a_sync_failure_only_a_changed_description_brings_ptp_back() {
        let (mut r, _, mut events) = sync_failed(true);
        r.set_ptp_ready(true);
        events.clear();
        // Played from arrival, each packet's transit by PTP at offset 0:
        // here the clocks agree again (53 frames, at offset 1000).
        let agrees = Some(53 - 1000);
        assert!(run(&mut r, 2_000, 5_000, agrees, 0, &mut events).is_empty());
        // The same description announced again: nothing.
        assert!(described(&mut r, 7_000, sap(1000), &mut events).is_empty());
        assert!(described(&mut r, 8_000, sap(1000), &mut events).is_empty());
        assert!(events.is_empty(), "{events:?}");
        assert!(r.arrival());
        // A sender restart does not by itself either.
        r.restarted(9_000 * MS, RestartKind::NewSsrc, &mut events);
        assert!(run(&mut r, 9_000, 100, agrees, 0, &mut events).is_empty());
        assert!(described(&mut r, 9_200, sap(1000), &mut events).is_empty());
        assert!(r.arrival());
        // Changed (a new version, after a grandmaster change, say): played
        // by PTP at its offset again.
        events.clear();
        let mut changed = stream(1000);
        changed.session_version = 2;
        let actions = described(&mut r, 10_000, (Some(SENDER), Ok(changed)), &mut events);
        assert_eq!(actions, [Action::Retime(Retime::Ptp(1000))]);
        assert_eq!(events, [ReceiveEvent::RetimedByPtp { offset: 1000 }]);
        assert!(!r.arrival());
        // Judged by PTP as ever from here.
        let actions = run(&mut r, 10_100, 2_000, Some(HALF_DAY), 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
    }

    #[test]
    fn after_a_sync_failure_a_changed_description_from_elsewhere_or_without_ptp_keeps_arrival() {
        let (mut r, _, mut events) = sync_failed(true);
        events.clear();
        let mut changed = stream(1000);
        changed.session_version = 2;
        // Not from the sender: not acted on.
        let elsewhere = Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99)));
        assert!(described(&mut r, 3_000, (elsewhere, Ok(changed.clone())), &mut events).is_empty());
        assert!(r.arrival());
        // No PTP time trusted: said once, kept.
        events.clear();
        assert!(described(
            &mut r,
            3_100,
            (Some(SENDER), Ok(changed.clone())),
            &mut events
        )
        .is_empty());
        assert!(described(&mut r, 3_200, (Some(SENDER), Ok(changed)), &mut events).is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::KeptOnArrival {
                why: "this receiver has no PTP lock it trusts for it".into()
            }]
        );
        assert!(r.arrival());
    }

    /// After `sync_failed(true)`, packets played from arrival whose transit
    /// by PTP at offset 0 fits offset 1000 (53 frames there).
    const FITS: Option<i32> = Some(53 - 1000);

    #[test]
    fn after_a_sync_failure_the_operator_brings_ptp_back() {
        let (mut r, _, mut events) = sync_failed(true);
        r.set_ptp_ready(true);
        run(&mut r, 2_000, 100, FITS, 0, &mut events);
        events.clear();
        assert_eq!(
            r.return_to_ptp(&mut events),
            Ok(vec![Action::Retime(Retime::Ptp(1000))])
        );
        assert_eq!(events, [ReceiveEvent::RetimedByPtp { offset: 1000 }]);
        assert!(!r.arrival());
        // Judged by PTP as ever from here.
        let actions = run(&mut r, 2_200, 2_000, Some(HALF_DAY), 0, &mut events);
        assert_eq!(actions, [Action::Hold(1000), Action::Request]);
    }

    fn refused(r: &mut Reanchoring, why: &str) {
        let mut events = Vec::new();
        assert_eq!(r.return_to_ptp(&mut events), Err(why.to_string()));
        assert_eq!(
            events,
            [ReceiveEvent::ReturnToPtpRefused { why: why.into() }]
        );
        assert!(events[0]
            .to_string()
            .starts_with("Not played by PTP again as asked: "));
    }

    #[test]
    fn the_operator_cannot_bring_back_a_stream_not_retimed_for_a_sync_failure() {
        let why = "it is not timed from its own packets for a sync failure";
        let mut plain = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        refused(&mut plain, why);
        // Nor one only reported.
        let (mut reported, _, _) = sync_failed(false);
        refused(&mut reported, why);
        // Nor twice.
        let (mut r, _, mut events) = sync_failed(true);
        r.set_ptp_ready(true);
        run(&mut r, 2_000, 100, FITS, 0, &mut events);
        assert!(r.return_to_ptp(&mut events).is_ok());
        refused(&mut r, why);
    }

    #[test]
    fn the_operator_cannot_bring_back_a_stream_with_no_ptp_lock_trusted() {
        let (mut r, _, mut events) = sync_failed(true);
        run(&mut r, 2_000, 100, FITS, 0, &mut events);
        refused(&mut r, "this receiver has no PTP lock it trusts for it");
        assert!(r.arrival());
    }

    #[test]
    fn the_operator_cannot_bring_back_a_stream_whose_packets_do_not_follow_ptp() {
        let (mut r, _, mut events) = sync_failed(true);
        r.set_ptp_ready(true);
        run(&mut r, 2_000, 100, Some(HALF_DAY), 0, &mut events);
        refused(&mut r, "its packets do not follow PTP at offset 1000");
        assert!(r.arrival());
    }

    #[test]
    fn the_operator_cannot_bring_back_a_stream_silent_for_a_protected_description() {
        let (mut r, _, mut events) = sync_failed(true);
        r.set_ptp_ready(true);
        run(&mut r, 2_000, 100, FITS, 0, &mut events);
        r.described_protected(2_100 * MS, Some(SENDER), "SRTP".into(), &mut events);
        refused(&mut r, "it is silent for a protected description");
        assert!(r.arrival());
        // A readable description from the sender ends the silence (it
        // plays again, from arrival); then it may come back.
        described(&mut r, 2_200, sap(1000), &mut events);
        assert!(r.arrival());
        assert!(r.return_to_ptp(&mut events).is_ok());
    }

    #[test]
    fn the_operator_cannot_bring_back_a_held_stream() {
        let (mut r, _, mut events) = sync_failed(true);
        r.set_ptp_ready(true);
        run(&mut r, 2_000, 100, FITS, 0, &mut events);
        r.state = State::Holding {
            since_ns: 2_100 * MS,
            told: false,
            reported_ns: 2_100 * MS,
            gave_up: false,
        };
        refused(&mut r, "it is held");
        assert!(r.holding() && r.arrival());
    }

    #[test]
    fn a_description_turned_direct_naming_another_clock_kind_is_not_timed_by_ptp() {
        let mut started = stream(0);
        started.media_clock_offset = None;
        let mut r = Reanchoring::new_clocked(
            &started,
            MediaClockKind::Sender,
            true,
            SourceKind::Rtsp,
            BEHIND,
        );
        r.set_ptp_ready(true);
        let mut events = Vec::new();
        run(&mut r, 0, 1_000, None, 0, &mut events);
        r.restarted(1_000 * MS, RestartKind::NewSsrc, &mut events);
        events.clear();
        let mut local = stream(5);
        local.ref_clock = RefClock::Local;
        let actions = r.described_clocked(
            1_100 * MS,
            None,
            Ok(local),
            MediaClockKind::Direct { offset: 5 },
            &mut events,
        );
        assert!(actions.is_empty());
        assert_eq!(
            events,
            [ReceiveEvent::KeptOnArrival {
                why: "it names another reference clock (local)".into()
            }]
        );
        assert!(
            events[0].to_string().contains("Receive the stream again"),
            "{}",
            events[0]
        );
    }

    #[test]
    fn a_forged_restart_and_sender_clocked_announcement_cannot_move_a_stream_that_plays_well() {
        let mut r = Reanchoring::new(&stream(1000), SourceKind::Sap, BEHIND);
        let mut events = Vec::new();
        run(&mut r, 0, 2_000, Some(53), 0, &mut events);
        // One forged packet with a new SSRC is a restart; the sender's own
        // keep coming and fitting.
        r.restarted(2_000 * MS, RestartKind::NewSsrc, &mut events);
        run(&mut r, 2_000, 500, Some(53), 0, &mut events);
        events.clear();
        assert!(sender_clocked(&mut r, 2_500, SENDER, &mut events).is_empty());
        assert!(!r.arrival() && !r.holding());
        assert_eq!(
            events,
            [ReceiveEvent::ChangeIgnored {
                what: "media clock direct=1000 → sender, its packets still following PTP".into()
            }]
        );
    }
}
