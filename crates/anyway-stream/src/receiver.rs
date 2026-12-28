// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Stream receiver: takes RTP packets in whatever order the network
//! delivers them and hands audio out by timestamp.
//!
//! Audio is stored in a ring addressed directly by RTP timestamp, so a late
//! or reordered packet simply lands in its own slot and a lost one leaves
//! silence. The reader asks for the frames at a given timestamp; choosing
//! that timestamp (the media clock minus the link offset) is the caller's
//! job, which keeps this type free of any clock.
//!
//! The [`Receiver`] is the writing side and belongs to the thread that
//! reads the socket. Audio comes out through readers ([`Receiver::reader`])
//! that any other thread can hold, a sound card's callback included: they
//! share the ring without a lock (see [`crate::ring`]).
//!
//! What arrived is counted twice. [`ReceiverStats`] is the count kept since
//! the first release, read through the receiver itself. [`ReceiveCounts`]
//! tells loss from a sender's restart, finds duplicates and packets that
//! came after their audio was played, and is published after each packet
//! for a [`CountsReader`] on any thread.

use std::sync::Arc;

use anyway_stream_proto::pcm::{self, Encoding};
use anyway_stream_proto::rtp::{RtpError, RtpPacket};
use anyway_stream_proto::ts_df::TsDf;

use crate::am824::{Am824Counts, Am824Reader, StatusBoard, StatusReader};
use crate::frame_guard::{FrameGuard, Heard, Verdict};
use crate::ring::{self, ChannelSet, RingChannels, RingReader, RingWriter, Snapshot};

/// Consecutive packets too old to store before the stream is taken to have
/// restarted with new timestamps.
const RESTART_AFTER: u32 = 50;

#[derive(Debug, Clone, Copy)]
/// What a [`Receiver`] is told about its stream, from its description.
#[non_exhaustive]
pub struct ReceiverConfig {
    /// The RTP payload type (0 to 127) of the stream's packets; packets with
    /// another are not stored.
    pub payload_type: u8,
    /// The sample encoding of the payload.
    pub encoding: Encoding,
    /// Channels in each frame.
    pub channels: usize,
    /// Frames per second.
    pub sample_rate: u32,
    /// Ring size in frames; rounded up to a power of two. It bounds the link
    /// offset: audio older than this is overwritten.
    pub capacity_frames: usize,
    /// The channels kept, all unless set: the ring takes memory for these
    /// only, and the others read as silence. [`Receiver::channels`] changes
    /// it while packets come.
    pub used: ChannelSet,
}

impl ReceiverConfig {
    /// A configuration for a stream of `channels` channels of `encoding`
    /// at `sample_rate`, whose packets carry `payload_type`, kept in a
    /// ring of `capacity_frames` frames. The struct is
    /// `#[non_exhaustive]`, so this is how code outside the crate builds
    /// one; fields stay public to read and to change after.
    pub fn new(
        payload_type: u8,
        encoding: Encoding,
        channels: usize,
        sample_rate: u32,
        capacity_frames: usize,
    ) -> Self {
        ReceiverConfig {
            payload_type,
            encoding,
            channels,
            sample_rate,
            capacity_frames,
            used: ChannelSet::ALL,
        }
    }
}

/// What has arrived, as counted since 0.1.0-alpha.1. Kept as it was for
/// callers that read it; [`ReceiveCounts`] counts loss, reordering and
/// restarts exactly, and can be read without the receiver.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct ReceiverStats {
    /// Packets stored, counting each once.
    pub packets: u64,
    /// Sequence numbers that never arrived (reduced when one turns up late).
    ///
    /// Taken from the sequence numbers alone, as a signed 16-bit
    /// difference, so it is wrong when the sender restarts with new
    /// numbers: a jump forward counts up to 32,767 as lost, and a jump back
    /// counts as one packet reordered (and one fewer lost) for every packet
    /// until the new numbers pass the old, which brings this to 0. A
    /// duplicate also counts one fewer lost. [`ReceiveCounts::lost`] has
    /// none of these errors.
    pub lost: u64,
    /// Packets that arrived after a later one. Counts duplicates too, and
    /// every packet after a sender restarted with lower sequence numbers
    /// (see `lost`); [`ReceiveCounts::reordered`] does not.
    pub reordered: u64,
    /// Packets too old to store.
    pub too_late: u64,
    /// Packets with the wrong payload type or a payload that is not whole frames.
    pub rejected: u64,
    /// Packets from a sender other than the one being played (another
    /// stream sent to the same address and port).
    pub other_senders: u64,
    /// Arrival jitter as RFC 3550 defines it, in nanoseconds.
    pub jitter_ns: f64,
    /// Smallest and largest (arrival − packet timestamp) seen, in frames,
    /// since the last [`Receiver::take_transit`]. The link offset must
    /// exceed the largest, plus one packet, to play without gaps.
    pub transit_frames: Option<(i32, i32)>,
}

/// Transits beyond this many seconds are not transits (see
/// [`ReceiverStats::transit_frames`]).
const MAX_TRANSIT_S: i64 = 10;

/// What has arrived, counted so that loss, lateness and a sender's restart
/// are told apart. Counted by the receiver as each packet comes in, from
/// its RTP header and where its audio lands; readable without the receiver
/// through a [`CountsReader`].
///
/// A packet is compared with the newest one before it. Sequence numbers
/// that move on by n with the timestamp moving on by n packets' worth are
/// in order (n = 1) or n − 1 lost. Anything else is a discontinuity, not
/// loss: a sequence in order with a timestamp that jumped is a
/// [`timestamp jump`](ReceiveCounts::timestamp_jumps); both jumping, and
/// not by the same number of packets, is a
/// [`sequence restart`](ReceiveCounts::sequence_restarts). Counting starts
/// again from that packet. A restart whose new sequence and timestamps
/// happen to agree, packet for packet, with loss is counted as loss: the
/// headers cannot tell them apart.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReceiveCounts {
    /// Packets taken from the sender being followed, duplicates included.
    pub packets: u64,
    /// Packets skipped where the timestamps moved on alike, less those that
    /// turned up later. Duplicates and restarts change nothing here.
    pub lost: u64,
    /// Packets stored after some of their audio had been played (see
    /// [`crate::ring::RingReader::mark_played`]): late, but kept. Their
    /// frames played as silence; a packet too old to store at all is
    /// counted in `too_late` instead. Timestamps are compared as they come:
    /// after a sender restart whose new timestamps lie behind what was
    /// played, its packets count here until playout catches up with them.
    pub late: u64,
    /// The frames of those packets that had been played before they came.
    pub late_frames: u64,
    /// Packets that arrived behind a later one, for the first time.
    pub reordered: u64,
    /// Packets whose sequence number had already arrived, among the last
    /// 1,024. They are stored again, as before; nothing else counts them.
    pub duplicates: u64,
    /// As [`ReceiverStats::too_late`].
    pub too_late: u64,
    /// As [`ReceiverStats::rejected`].
    pub rejected: u64,
    /// As [`ReceiverStats::other_senders`].
    pub other_senders: u64,
    /// Times another sender (a new SSRC) was taken to be this stream's
    /// sender restarted, after a run of its packets with none from the old.
    pub ssrc_changes: u64,
    /// Times the sequence numbers and the timestamps both jumped, by
    /// different numbers of packets: a sender that restarted with a new
    /// sequence base.
    pub sequence_restarts: u64,
    /// Times the timestamps jumped with the sequence numbers in order: a
    /// sender that skipped audio, or whose clock stepped.
    pub timestamp_jumps: u64,
    /// As [`ReceiverStats::jitter_ns`].
    pub jitter_ns: f64,
    /// Packets that continue the stream as it was before the last
    /// sequence restart or timestamp jump: stragglers and duplicates of
    /// the old stream. Each counts once here and nowhere else (not as a
    /// restart, nor in `lost`, `reordered`, `duplicates` or `late`); they
    /// are stored as any packet is.
    pub old_stream: u64,
    /// Times the receiver forgot the stream other than for the restarts
    /// above: [`Receiver::reset`] called by its host, or a run of packets
    /// too old to store (counted in `too_late` too) that did not follow
    /// one of those restarts: a jump back past the ring is one restart.
    pub resets: u64,
    /// Packets skipped, where the timestamps moved on alike, by the first
    /// packet after the machine slept ([`Receiver::note_sleep`]): sent while
    /// it was asleep, never received, and not counted in `lost`.
    pub slept: u64,
    /// As `slept`, by the first packet after the network interface came
    /// back ([`Receiver::note_away`]): sent while it was away.
    pub away: u64,
    /// As `slept`, by the first packet after the stream was away: no packet
    /// came for [`STOPPED_AFTER_NS`] (the stream was taken to have stopped)
    /// and then they came again with the sequence numbers and timestamps
    /// carried on as if no time had passed, as a sender power-cycled does.
    /// The cause is not known: the sender may have been off, or the network
    /// between it and this machine down while it sent. Not counted in
    /// `lost`. The count is taken from the timestamps' distance, which is
    /// good up to 2^31 frames (the sequence numbers' 65536 wrap does not
    /// limit it); a stop longer than that is a restart.
    pub sender_away: u64,
    /// F32 streams only: samples that came as NaN or ±infinity, stored as
    /// +0.0 ([`Encoding::F32`]) but with [`Receiver::keep_float_bits`]. A duplicate's are not counted again, nor
    /// those of a packet from before a restart whose frames the ring
    /// already holds (a copy of a straggler stored before).
    pub non_finite: u64,
    /// F32 streams only: samples that came subnormal, stored as 0.0 of the
    /// same sign. A duplicate's are not counted again.
    pub subnormal: u64,
    /// The time-stamped delay factor (TS-DF) of the last whole second of
    /// arrivals, in nanoseconds: how far the packets' arrivals strayed
    /// from their timestamps' spacing, late less early, over that second
    /// (EBU Tech 3337 clause 3.1; SMPTE RP 2110-25 clause 4.11.1's audio
    /// delay variance, the sender jitter of AES67 clause 7.5 as this
    /// machine sees it). 0 until the first second ends. See
    /// [`crate::proto::ts_df`]: arrivals are on this machine's clock, so a
    /// sender whose clock runs `p` ppm from it adds up to `p` µs; loss
    /// does not count. A sleep, the interface away, a restart of the
    /// stream or a jump in its timestamps drops the second in progress.
    pub ts_df_ns: u64,
    /// The largest [`ts_df_ns`](ReceiveCounts::ts_df_ns) of any second.
    pub ts_df_worst_ns: u64,
    /// Whole seconds measured for [`ts_df_ns`](ReceiveCounts::ts_df_ns).
    pub ts_df_periods: u64,
    /// Packets stored as silence because they are not in the format
    /// described: their payloads, read as described, hold other numbers of
    /// frames than their timestamps move by (RFC 3550 section 5.1). So
    /// from the third such packet in a row, which silences the two before
    /// it too, to the second packet that fits again. A count that goes up
    /// says the sender has changed its channels, encoding or packet time,
    /// and the description is to be read again. A right stream never
    /// counts here, whatever is lost, doubled, out of order or restarted.
    /// Not told: a format whose frames are as long in bytes, and another
    /// sampling rate.
    pub misframed: u64,
    /// AM824 streams only: what the AES3 reading counted
    /// ([`crate::am824::Am824Reader`]); `None` for another encoding.
    pub am824: Option<Am824Counts>,
}

impl ReceiveCounts {
    /// Every restart of every kind: SSRC changes, sequence restarts,
    /// timestamp jumps and resets. Each is told to the ring once, so this
    /// is the count a playout reading it sees (see
    /// [`crate::ring::RingReader::restarts`]).
    pub fn restarts(&self) -> u64 {
        self.ssrc_changes + self.sequence_restarts + self.timestamp_jumps + self.resets
    }

    fn words(&self) -> [u64; COUNT_WORDS] {
        let mut words = [0; COUNT_WORDS];
        words[..AM824_WORD].copy_from_slice(&[
            self.packets,
            self.lost,
            self.late,
            self.late_frames,
            self.reordered,
            self.duplicates,
            self.too_late,
            self.rejected,
            self.other_senders,
            self.ssrc_changes,
            self.sequence_restarts,
            self.timestamp_jumps,
            self.jitter_ns.to_bits(),
            self.old_stream,
            self.resets,
            self.slept,
            self.away,
            self.sender_away,
            self.non_finite,
            self.subnormal,
            self.ts_df_ns,
            self.ts_df_worst_ns,
            self.ts_df_periods,
            self.misframed,
        ]);
        if let Some(am824) = self.am824 {
            words[AM824_WORD] = 1;
            words[AM824_WORD + 1..].copy_from_slice(&am824.words());
        }
        words
    }

    fn from_words(w: [u64; COUNT_WORDS]) -> Self {
        ReceiveCounts {
            packets: w[0],
            lost: w[1],
            late: w[2],
            late_frames: w[3],
            reordered: w[4],
            duplicates: w[5],
            too_late: w[6],
            rejected: w[7],
            other_senders: w[8],
            ssrc_changes: w[9],
            sequence_restarts: w[10],
            timestamp_jumps: w[11],
            jitter_ns: f64::from_bits(w[12]),
            old_stream: w[13],
            resets: w[14],
            slept: w[15],
            away: w[16],
            sender_away: w[17],
            non_finite: w[18],
            subnormal: w[19],
            ts_df_ns: w[20],
            ts_df_worst_ns: w[21],
            ts_df_periods: w[22],
            misframed: w[23],
            am824: (w[AM824_WORD] != 0).then(|| Am824Counts::from_words(&w[AM824_WORD + 1..])),
        }
    }
}

/// Where the AM824 words start: a flag, then [`Am824Counts`].
const AM824_WORD: usize = 24;
const COUNT_WORDS: usize = AM824_WORD + 1 + Am824Counts::WORDS;

/// Reads a receiver's [`ReceiveCounts`] from any thread, without the
/// receiver and without a lock: the receiver publishes them after each
/// packet, and this reads them as one set.
#[derive(Clone)]
pub struct CountsReader(Arc<Snapshot<COUNT_WORDS>>);

impl CountsReader {
    /// The counts as of the last packet. Waits out a packet being counted
    /// this instant: it loops, yielding, until the receiver is done, which
    /// on a real-time thread of higher priority than the receiver's can
    /// take as long as the receiver is kept from running. Use
    /// [`CountsReader::try_read`] on such a thread.
    pub fn read(&self) -> ReceiveCounts {
        ReceiveCounts::from_words(self.0.read())
    }

    /// [`CountsReader::read`], or `None` if a packet is being counted
    /// this instant. Never waits.
    pub fn try_read(&self) -> Option<ReceiveCounts> {
        self.0.try_read().map(ReceiveCounts::from_words)
    }
}

impl std::fmt::Debug for CountsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CountsReader").field(&self.read()).finish()
    }
}

/// Sequence numbers remembered, for telling a duplicate from a packet
/// that arrives late.
const SEEN: usize = 1024;
const NOT_SEEN: u32 = u32::MAX;

/// What a packet was, by its header against the newest before it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Arrival {
    First,
    InOrder,
    Reordered,
    Duplicate,
    Restart,
    /// From the stream as it was before the last restart.
    OldStream,
}

/// How many packets on from `from` (sequence number, timestamp) a packet
/// is, if its timestamp moved by the same number of packets of `frames`
/// as its sequence number did, counting the sequence number modulo 2^16:
/// `None` if they disagree. The timestamp carries the distance, so an
/// outage of any length up to 2^31 frames is told from a restart.
fn continues(from: (u16, u32), sequence: u16, timestamp: u32, frames: u32) -> Option<i64> {
    let moved = timestamp.wrapping_sub(from.1) as i32 as i64;
    let frames = frames as i64;
    if frames == 0 || moved % frames != 0 {
        return None;
    }
    let packets = moved / frames;
    (packets.rem_euclid(1 << 16) == sequence.wrapping_sub(from.0) as i64).then_some(packets)
}

/// The counting behind [`ReceiveCounts`]: the newest packet's header and
/// which sequence numbers came.
struct Tracker {
    /// The newest packet's sequence number, timestamp and frames.
    newest: Option<(u16, u32, u32)>,
    /// The newest packet before the last restart, to know its stragglers.
    old: Option<(u16, u32, u32)>,
    /// For each sequence number modulo [`SEEN`], the last one seen there.
    seen: Box<[u32]>,
}

impl Tracker {
    fn new() -> Self {
        Tracker {
            newest: None,
            old: None,
            seen: vec![NOT_SEEN; SEEN].into_boxed_slice(),
        }
    }

    fn forget(&mut self) {
        self.newest = None;
        self.old = None;
        self.seen.fill(NOT_SEEN);
    }

    fn mark(&mut self, sequence: u16) {
        self.seen[sequence as usize % SEEN] = sequence as u32;
    }

    /// `held`: whether the ring already holds every frame of the packet,
    /// for telling a duplicate further back than [`SEEN`] remembers.
    fn take(
        &mut self,
        sequence: u16,
        timestamp: u32,
        frames: u32,
        held: bool,
        unheard: Option<Unheard>,
        counts: &mut ReceiveCounts,
    ) -> Arrival {
        let Some((newest, newest_timestamp, newest_frames)) = self.newest else {
            self.forget();
            self.newest = Some((sequence, timestamp, frames));
            self.mark(sequence);
            return Arrival::First;
        };
        let from = (newest, newest_timestamp);
        let packets = continues(from, sequence, timestamp, newest_frames)
            .or_else(|| continues(from, sequence, timestamp, frames));
        let Some(packets) = packets else {
            let old = self.old.filter(|&(s, t, f)| {
                continues((s, t), sequence, timestamp, f)
                    .or_else(|| continues((s, t), sequence, timestamp, frames))
                    .is_some()
            });
            if old.is_some() {
                counts.old_stream += 1;
                return Arrival::OldStream;
            }
            if sequence.wrapping_sub(newest) == 1 {
                counts.timestamp_jumps += 1;
            } else {
                counts.sequence_restarts += 1;
            }
            let before = self.newest;
            self.forget();
            self.old = before;
            self.newest = Some((sequence, timestamp, frames));
            self.mark(sequence);
            return Arrival::Restart;
        };
        if packets > 0 {
            // Clear what was skipped, so that an old number wrapped round
            // is not taken for one just seen.
            for skipped in 1..packets.min(SEEN as i64) {
                let at = newest.wrapping_add(skipped as u16);
                self.seen[at as usize % SEEN] = NOT_SEEN;
            }
            match unheard {
                Some(Unheard::Slept) => counts.slept += (packets - 1) as u64,
                Some(Unheard::Away) => counts.away += (packets - 1) as u64,
                Some(Unheard::Sender) => counts.sender_away += (packets - 1) as u64,
                None => counts.lost += (packets - 1) as u64,
            }
            self.newest = Some((sequence, timestamp, frames));
            self.mark(sequence);
            return Arrival::InOrder;
        }
        let remembered = -packets < SEEN as i64;
        if (remembered && self.seen[sequence as usize % SEEN] == sequence as u32)
            || (!remembered && held)
        {
            counts.duplicates += 1;
            return Arrival::Duplicate;
        }
        if -packets < SEEN as i64 {
            self.mark(sequence);
        }
        counts.lost = counts.lost.saturating_sub(1);
        counts.reordered += 1;
        Arrival::Reordered
    }
}

/// How long after a sleep was noticed its gap may still come: past this,
/// a packet that continues the stream ends it.
const SLEEP_GAP_WITHIN_NS: i64 = 1_000_000_000;

/// A packet that carries the stream on this much later than its timestamp says
/// (0.9 s) comes after a pause of its sender's. More than any playout's delay
/// for the network, so that what was held had its time.
const PAUSED_NS: i64 = 900_000_000;

/// No packet for this long (5 s) and the stream is taken to have stopped:
/// what comes after is a stream that returned, whose gap is not loss.
pub const STOPPED_AFTER_NS: i64 = 5_000_000_000;

/// Why packets were not heard: their gap is not loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unheard {
    Slept,
    Away,
    /// The sender: nothing came for [`STOPPED_AFTER_NS`].
    Sender,
}

/// The writing side of a stream's ring: takes packets, stores their audio by
/// timestamp, and counts what arrived. See the module's text.
pub struct Receiver {
    config: ReceiverConfig,
    ring: RingWriter,
    /// The sender being played, and how many packets in a row came from
    /// someone else.
    sender: Option<u32>,
    foreign_run: u32,
    next_sequence: Option<u16>,
    stale_run: u32,
    /// A restart was counted and told since the last packet stored.
    restart_unstored: bool,
    /// The machine slept, noticed at this local time, and no packet of the
    /// sender has skipped or started the stream again since.
    asleep: Option<(Unheard, i64)>,
    /// Whether the next packet is the old count's new sequence reference:
    /// the first after a sleep or an away was noted.
    rebase: bool,
    /// The packet being taken began a stop's return (see
    /// [`STOPPED_AFTER_NS`]); its gap is booked below, once.
    stopped_unbooked: bool,
    /// What the last return from a stop booked as `sender_away`, and when:
    /// moved to `slept` or `away` if the machine's notice of that cause
    /// comes just after the first packet.
    last_stop_booked: Option<(u64, i64)>,
    last_arrival: Option<(i64, u32)>,
    ts_df: TsDf,
    stats: ReceiverStats,
    scratch: Vec<f32>,
    /// See [`Receiver::keep_float_bits`].
    float_bits: bool,
    tracker: Tracker,
    guard: FrameGuard,
    counts: ReceiveCounts,
    published: Arc<Snapshot<COUNT_WORDS>>,
    /// AM824 streams only: what reads AES3 in place of `pcm`.
    am824: Option<Am824Reader>,
}

impl Receiver {
    /// A receiver with an empty ring of `config.capacity_frames` frames (rounded
    /// up to a power of two, at least 64) and nothing counted.
    ///
    /// # Panics
    ///
    /// Where [`Receiver::try_new`] fails.
    pub fn new(config: ReceiverConfig) -> Self {
        match Receiver::try_new(config) {
            Ok(receiver) => receiver,
            Err(error) => panic!("a receiver of {} channels: {error}", config.channels),
        }
    }

    /// [`Receiver::new`], or why there is no room for its ring: see
    /// [`ring::ring_of`].
    pub fn try_new(config: ReceiverConfig) -> std::io::Result<Self> {
        let (ring, _) = ring::ring_of(config.channels, config.capacity_frames, config.used)?;
        let am824 = (config.encoding == Encoding::Am824).then(|| {
            let channels = config.channels.clamp(1, u16::MAX as usize) as u16;
            Am824Reader::new(channels, Arc::new(StatusBoard::new(channels)))
        });
        let mut counts = ReceiveCounts::default();
        counts.am824 = am824.as_ref().map(Am824Reader::counts);
        Ok(Receiver {
            config,
            ring,
            sender: None,
            foreign_run: 0,
            next_sequence: None,
            stale_run: 0,
            restart_unstored: false,
            asleep: None,
            rebase: false,
            stopped_unbooked: false,
            last_stop_booked: None,
            last_arrival: None,
            ts_df: TsDf::new(config.sample_rate),
            stats: ReceiverStats::default(),
            scratch: Vec::new(),
            float_bits: false,
            tracker: Tracker::new(),
            guard: FrameGuard::default(),
            published: Arc::new(Snapshot::new(counts.words())),
            counts,
            am824,
        })
    }

    /// Whether an F32 stream's samples are stored with the bits they came
    /// with, NaN, ±infinity and subnormals too, for a recording. By default
    /// (`false`) those are stored as zero ([`Encoding::F32`]), fit to be
    /// played. They are counted either way.
    pub fn keep_float_bits(&mut self, keep: bool) {
        self.float_bits = keep;
    }

    /// Says which of the stream's channels are kept, from another thread
    /// while packets come: see [`RingChannels::set`].
    pub fn channels(&self) -> RingChannels {
        self.ring.channels()
    }

    /// AM824 streams only: a reader of each AES3 signal's channel status
    /// and mute state, for any thread. `None` for another encoding.
    pub fn status_reader(&self) -> Option<StatusReader> {
        self.am824
            .as_ref()
            .map(|reader| StatusReader::new(reader.board().clone()))
    }

    /// What has arrived, counted exactly (see [`ReceiveCounts`]).
    pub fn counts(&self) -> ReceiveCounts {
        self.counts
    }

    /// Reads [`Receiver::counts`] from another thread, without this
    /// receiver or its lock.
    pub fn counts_reader(&self) -> CountsReader {
        CountsReader(self.published.clone())
    }

    /// The ring's size in frames: `config.capacity_frames` rounded up to a power
    /// of two, at least 64.
    pub fn capacity_frames(&self) -> usize {
        self.ring.capacity_frames()
    }

    /// A reader of this stream's audio, for this or any other thread.
    /// Frames that have not arrived, or that are older than the ring
    /// holds, read as silence. Each reader counts its own underruns.
    pub fn reader(&self) -> RingReader {
        self.ring.reader()
    }

    /// One past the last frame any reader said it played
    /// ([`RingReader::mark_played`]), if one did.
    pub(crate) fn played(&self) -> Option<u32> {
        self.ring.played()
    }

    /// Stores one packet, and returns its timestamp if it was taken: from
    /// the sender being followed, and recent enough to hold.
    /// `arrival_local_ns` feeds the jitter figure;
    /// `arrival_timestamp`, the media clock's RTP timestamp at arrival when
    /// the caller has a locked clock, feeds the transit figure.
    pub fn push(
        &mut self,
        packet: &[u8],
        arrival_local_ns: i64,
        arrival_timestamp: Option<u32>,
    ) -> Result<Option<u32>, RtpError> {
        let taken = self.take(packet, arrival_local_ns, arrival_timestamp);
        self.counts.packets = self.stats.packets;
        self.counts.too_late = self.stats.too_late;
        self.counts.rejected = self.stats.rejected;
        self.counts.other_senders = self.stats.other_senders;
        self.counts.jitter_ns = self.stats.jitter_ns;
        self.published.write(self.counts.words());
        taken
    }

    /// Counts a packet refused before it could be read (one cut short by
    /// the read: see `receive_session`), in [`ReceiverStats::rejected`].
    pub(crate) fn count_rejected(&mut self) {
        self.stats.rejected += 1;
        self.counts.rejected = self.stats.rejected;
        self.published.write(self.counts.words());
    }

    fn take(
        &mut self,
        packet: &[u8],
        arrival_local_ns: i64,
        arrival_timestamp: Option<u32>,
    ) -> Result<Option<u32>, RtpError> {
        let packet = RtpPacket::parse(packet)?;
        // A whole number of frames (L20 packs two samples in five bytes,
        // so its last byte may be half used: RFC 3190 clause 4).
        let frames = self
            .config
            .encoding
            .whole_frames(packet.payload.len(), self.config.channels)
            .unwrap_or(0);
        if packet.header.payload_type != self.config.payload_type
            || frames == 0
            || frames > self.capacity_frames()
        {
            self.stats.rejected += 1;
            return Ok(None);
        }
        // One sender at a time. Two streams sent to the same address would
        // otherwise be woven together. A sender that restarts comes back
        // with a new identity, so a long enough run of strangers with
        // nothing from the old sender is taken to be its successor.
        match self.sender {
            Some(sender) if sender != packet.header.ssrc => {
                self.stats.other_senders += 1;
                self.foreign_run += 1;
                self.ring.note_stranger(true);
                if self.foreign_run < RESTART_AFTER {
                    return Ok(None);
                }
                self.counts.ssrc_changes += 1;
                self.ring.note_restart();
                self.forget();
            }
            _ => {}
        }
        self.sender = Some(packet.header.ssrc);
        if std::mem::take(&mut self.foreign_run) > 0 {
            self.ring.note_stranger(false);
        }
        self.stats.packets += 1;
        let timestamp = packet.header.timestamp;

        // The stream stopped and came back: the gap is the sender's being
        // away (not loss), and this packet is the new reference. Not when a
        // sleep or the interface's absence is already being told (those
        // clear the arrival time).
        if self.asleep.is_none()
            && self
                .last_arrival
                .is_some_and(|(last_ns, _)| arrival_local_ns - last_ns >= STOPPED_AFTER_NS)
        {
            self.asleep = Some((Unheard::Sender, arrival_local_ns));
            self.rebase = true;
            self.stopped_unbooked = true;
        }

        // Sequence accounting.
        match self.next_sequence {
            None => self.next_sequence = Some(packet.header.sequence.wrapping_add(1)),
            // After a sleep or the interface away, the gap may be past half
            // the sequence numbers: the first packet after it is the new
            // reference, not a reordered one (nor is its gap loss).
            Some(_) if self.rebase => {
                self.next_sequence = Some(packet.header.sequence.wrapping_add(1));
            }
            Some(expected) => {
                let ahead = packet.header.sequence.wrapping_sub(expected) as i16;
                if ahead >= 0 {
                    if self.asleep.is_none() {
                        self.stats.lost += ahead as u64;
                    }
                    self.next_sequence = Some(packet.header.sequence.wrapping_add(1));
                } else {
                    self.stats.reordered += 1;
                    self.stats.lost = self.stats.lost.saturating_sub(1);
                }
            }
        }
        self.rebase = false;

        // Whether it is in the format described. If not, its true frames
        // are the ones counted with, so that loss still is told from jumps.
        let verdict = self.guard.take(Heard {
            sequence: packet.header.sequence,
            timestamp,
            frames: frames as u32,
            bytes: packet.payload.len() as u32,
        });
        let sent_frames = match verdict {
            Verdict::Fits => frames as u32,
            Verdict::Found(_, sent) | Verdict::Wrong(sent) => sent,
        };
        if let Verdict::Found(before, sent) = verdict {
            for heard in before {
                self.put_silence(heard.timestamp, heard.frames.max(sent));
            }
            self.counts.misframed += before.len() as u64;
            if let Some(am824) = &mut self.am824 {
                am824.reset();
                self.counts.am824 = Some(am824.counts());
            }
        }

        let held = self.ring.holds(timestamp, sent_frames);
        let slept_before = self.unheard_total();
        let sender_before = self.counts.sender_away;
        let arrival = self.tracker.take(
            packet.header.sequence,
            timestamp,
            sent_frames,
            held,
            self.asleep.map(|(why, _)| why),
            &mut self.counts,
        );
        // A stop's return has no queued packets behind it: the window ends
        // with its first packet, and a gap after it is loss.
        if std::mem::take(&mut self.stopped_unbooked) {
            let booked = self.counts.sender_away - sender_before;
            if booked > 0 {
                self.last_stop_booked = Some((booked, arrival_local_ns));
            }
            if matches!(self.asleep, Some((Unheard::Sender, _))) {
                self.asleep = None;
            }
        }
        // Packets queued before the sleep continue the stream with no gap,
        // and the gap after them is still the sleep's: the sleep is over at
        // the first packet that skips (its gap counted as slept) or starts
        // the stream again. Not by arrival time: after a real suspend the
        // queued packets' stamps are those of the read (see
        // `net::recv_timestamped`), as fresh as the first after the sleep.
        // Nor kept for ever: a sleep the socket's buffer absorbed leaves no
        // gap, and the stream continuing for more than a second after it
        // was noticed (the queued packets are read in far less) ends it.
        if self.asleep.is_some_and(|(_, noticed)| {
            self.unheard_total() != slept_before
                || matches!(arrival, Arrival::Restart | Arrival::First)
                || (arrival == Arrival::InOrder && arrival_local_ns - noticed > SLEEP_GAP_WITHIN_NS)
        }) {
            self.asleep = None;
        }
        if arrival == Arrival::Restart {
            self.ring.note_restart();
            self.restart_unstored = true;
            if let Some(am824) = &mut self.am824 {
                am824.reset();
            }
        }

        // A sender that paused, and goes on with the next timestamp: what it
        // sent before the pause was heard long ago, and is not to be heard
        // again just before what comes now, whatever its sequence numbers. (Or a
        // network that stood still that long: then what was before is past too.)
        if let Some((last_ns, last_timestamp)) = self.last_arrival {
            let sent = i64::from(timestamp.wrapping_sub(last_timestamp) as i32) * 1_000_000_000
                / i64::from(self.config.sample_rate);
            let goes_on = matches!(arrival, Arrival::InOrder | Arrival::Restart) && sent >= 0;
            if goes_on && arrival_local_ns - last_ns - sent >= PAUSED_NS {
                self.ring.note_resumed(timestamp);
            }
        }

        // Arrival statistics. TS-DF's second starts again where the jitter
        // figure forgets the last arrival (a sleep, the interface away, the
        // stream forgotten) and at a restart: no network's doing. A packet
        // of the old stream is on another timeline, and not measured.
        if self.last_arrival.is_none() || matches!(arrival, Arrival::Restart | Arrival::First) {
            self.ts_df.restart();
        }
        let period = match arrival {
            Arrival::OldStream => None,
            _ => self.ts_df.arrival(arrival_local_ns, timestamp),
        };
        if let Some(period) = period {
            self.counts.ts_df_ns = period.ts_df_ns;
            self.counts.ts_df_worst_ns = self.counts.ts_df_worst_ns.max(period.ts_df_ns);
            self.counts.ts_df_periods += 1;
        }
        if let Some((last_ns, last_timestamp)) = self.last_arrival {
            let sent_apart = timestamp.wrapping_sub(last_timestamp) as i32 as f64 * 1e9
                / self.config.sample_rate as f64;
            let deviation = ((arrival_local_ns - last_ns) as f64 - sent_apart).abs();
            self.stats.jitter_ns += (deviation - self.stats.jitter_ns) / 16.0;
        }
        self.last_arrival = Some((arrival_local_ns, timestamp));
        if let Some(now) = arrival_timestamp {
            let transit = now.wrapping_sub(timestamp) as i32;
            // A transit beyond 10 s is the stream being re-anchored (its
            // sender restarted), not a transit: kept out of the range.
            let sane = (transit as i64).abs() <= MAX_TRANSIT_S * self.config.sample_rate as i64;
            if sane {
                self.stats.transit_frames = Some(match self.stats.transit_frames {
                    Some((low, high)) => (low.min(transit), high.max(transit)),
                    None => (transit, transit),
                });
            }
        }

        // Placement. A packet behind the newest lands in its own slot if
        // the ring still covers it.
        if let Some(head) = self.ring.head() {
            let behind = head.wrapping_sub(timestamp) as i32;
            if behind > 0 && behind as usize > self.capacity_frames() {
                self.stats.too_late += 1;
                self.stale_run += 1;
                if self.stale_run >= RESTART_AFTER {
                    // A restart already counted and told, whose packets
                    // all lay too far back: let go of the old stream
                    // without counting it again.
                    if self.restart_unstored {
                        self.forget();
                    } else {
                        self.reset();
                    }
                }
                return Ok(None);
            }
        }
        self.stale_run = 0;
        self.restart_unstored = false;

        // Late but kept: some of it has already been played, as silence.
        let counted = !matches!(arrival, Arrival::Duplicate | Arrival::OldStream);
        if let (Some(played), true) = (self.ring.played(), counted) {
            let behind = played.wrapping_sub(timestamp) as i32;
            if behind > 0 {
                self.counts.late += 1;
                let late = (behind as u64).min(u64::from(sent_frames));
                self.counts.late_frames += late;
                self.ring.note_late(late);
            }
        }

        if verdict != Verdict::Fits {
            if arrival != Arrival::Duplicate {
                self.counts.misframed += 1;
            }
            self.put_silence(timestamp, sent_frames);
            return Ok(Some(timestamp));
        }
        self.scratch.resize(frames * self.config.channels, 0.0);
        if let Some(am824) = &mut self.am824 {
            // AES3 decides what is audio: muted samples come as silence.
            if arrival == Arrival::OldStream {
                // Not the stream being followed: it must not move or
                // re-time the reading, whatever its timestamp, and is
                // stored as silence (the mute in force is not its own).
                am824.read_stale(packet.payload, &mut self.scratch);
            } else {
                am824.read(timestamp, packet.payload, &mut self.scratch);
            }
            self.counts.am824 = Some(am824.counts());
            self.ring.put(timestamp, &self.scratch);
            return Ok(Some(timestamp));
        }
        let decoded =
            pcm::decode_f32_counted(self.config.encoding, packet.payload, &mut self.scratch);
        if self.float_bits && decoded.non_finite + decoded.subnormal > 0 {
            let words = packet.payload.as_chunks::<4>().0;
            for (sample, bytes) in self.scratch.iter_mut().zip(words) {
                *sample = f32::from_bits(u32::from_be_bytes(*bytes));
            }
        }
        // Each sample that came is counted once: not again for a
        // duplicate, nor for a packet of the old stream (which has no
        // seen-set) whose frames the ring already holds, a copy of one
        // stored before.
        let copy = match arrival {
            Arrival::Duplicate => true,
            Arrival::OldStream => held,
            _ => false,
        };
        if !copy {
            self.counts.non_finite += decoded.non_finite as u64;
            self.counts.subnormal += decoded.subnormal as u64;
        }
        self.ring.put(timestamp, &self.scratch);
        Ok(Some(timestamp))
    }

    /// Stores `frames` frames of silence at `timestamp`, if the ring still
    /// covers it. Allocates nothing: written in pieces as long as a packet
    /// already decoded.
    fn put_silence(&mut self, timestamp: u32, frames: u32) {
        let capacity = self.capacity_frames();
        let covered = self.ring.head().is_none_or(|head| {
            let behind = head.wrapping_sub(timestamp) as i32;
            behind <= 0 || behind as usize <= capacity
        });
        let channels = self.config.channels;
        let piece = (self.scratch.len() / channels) as u32;
        if !covered || piece == 0 {
            return;
        }
        self.scratch.fill(0.0);
        let mut done = 0;
        while done < frames {
            let now = piece.min(frames - done);
            let samples = &self.scratch[..now as usize * channels];
            self.ring.put(timestamp.wrapping_add(done), samples);
            done += now;
        }
    }

    /// The machine slept, as noticed at local time `noticed_ns`: the
    /// packets sent meanwhile were never received. The first packet taken
    /// after this that continues the stream but skips some counts them in
    /// [`ReceiveCounts::slept`], not as lost; those queued before the
    /// sleep continue it with no gap and leave the gap after them to the
    /// sleep, whatever their arrival times say. One that does not continue
    /// it is a restart as ever (the sender may have restarted meanwhile),
    /// and ends the sleep too: a gap after either is loss again. So does a
    /// packet that continues it with no gap, arriving more than a second
    /// after `noticed_ns` (the sleep's packets were all in the socket's
    /// buffer). Nor does the gap count as jitter.
    pub fn note_sleep(&mut self, noticed_ns: i64) {
        self.rebook_stop(noticed_ns, Unheard::Slept);
        self.asleep = Some((Unheard::Slept, noticed_ns));
        self.rebase = true;
        self.last_arrival = None;
    }

    /// The network interface the stream comes in on went away, or came
    /// back, as noticed at local time `noticed_ns` (see [`crate::link`]):
    /// the packets sent meanwhile were never received. As
    /// [`Receiver::note_sleep`], counting the gap in [`ReceiveCounts::away`].
    pub fn note_away(&mut self, noticed_ns: i64) {
        self.rebook_stop(noticed_ns, Unheard::Away);
        self.asleep = Some((Unheard::Away, noticed_ns));
        self.rebase = true;
        self.last_arrival = None;
    }

    /// Forgets the stream position, for a sender that restarted.
    ///
    /// This counts in [`ReceiveCounts::resets`] and is told to the ring as
    /// a restart, so a playout reading it calls the silence that follows
    /// [`crate::delivery::SilenceCause::SenderRestart`].
    pub fn reset(&mut self) {
        self.counts.resets += 1;
        self.ring.note_restart();
        // Published after forgetting: an AM824 stream's signals are
        // waiting again.
        self.forget();
        self.published.write(self.counts.words());
    }

    /// A cause noticed within [`SLEEP_GAP_WITHIN_NS`] after a return was
    /// booked as the stream's being away: it was the machine's or the
    /// interface's, so the count moves there.
    fn rebook_stop(&mut self, noticed_ns: i64, why: Unheard) {
        let Some((n, at)) = self.last_stop_booked.take() else {
            return;
        };
        if noticed_ns - at > SLEEP_GAP_WITHIN_NS {
            return;
        }
        self.counts.sender_away -= n;
        match why {
            Unheard::Slept => self.counts.slept += n,
            _ => self.counts.away += n,
        }
    }

    /// Packets counted as not heard, of every kind.
    fn unheard_total(&self) -> u64 {
        self.counts.slept + self.counts.away + self.counts.sender_away
    }

    fn forget(&mut self) {
        if let Some(am824) = &mut self.am824 {
            am824.reset();
            self.counts.am824 = Some(am824.counts());
        }
        self.ring.reset();
        self.tracker.forget();
        self.guard.forget();
        self.next_sequence = None;
        self.stale_run = 0;
        self.restart_unstored = false;
        self.last_arrival = None;
    }

    /// One past the newest timestamp received.
    pub fn head(&self) -> Option<u32> {
        self.ring.head()
    }

    /// What has arrived, by [`ReceiverStats`]'s older counting. Prefer
    /// [`Receiver::counts`].
    pub fn stats(&self) -> ReceiverStats {
        self.stats
    }

    /// Returns the transit range gathered so far and starts a new one.
    pub fn take_transit(&mut self) -> Option<(i32, i32)> {
        self.stats.transit_frames.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sender::Packetizer;

    const CHANNELS: usize = 2;
    const FRAMES: usize = 48;

    fn receiver() -> Receiver {
        Receiver::new(ReceiverConfig {
            payload_type: 97,
            encoding: Encoding::L24,
            channels: CHANNELS,
            sample_rate: 48_000,
            capacity_frames: 1024,
            used: ChannelSet::ALL,
        })
    }

    /// Frame `n` carries the value n/2^20 on the left and its negative on
    /// the right, so any misplaced frame is detectable.
    fn value(frame: u32) -> f32 {
        (frame % 1_000_000) as f32 / 1_048_576.0
    }

    fn packets(start: u32, count: usize) -> Vec<Vec<u8>> {
        let mut packetizer = Packetizer::new(97, Encoding::L24, CHANNELS, 0x1234, 65_530);
        (0..count)
            .map(|p| {
                let first = start.wrapping_add((p * FRAMES) as u32);
                let mut audio = Vec::new();
                for f in 0..FRAMES as u32 {
                    let v = value(first.wrapping_add(f));
                    audio.extend_from_slice(&[v, -v]);
                }
                let mut out = Vec::new();
                packetizer.packet(first, &audio, &mut out);
                out
            })
            .collect()
    }

    /// An F32 stream: every normal value and ±0.0 reaches the ring bit for
    /// bit, values above full scale included; NaN, ±infinity and
    /// subnormals arrive as zero (the subnormal's sign kept) and are
    /// counted, once: a duplicate is stored again but not counted again.
    #[test]
    fn f32_values_reach_the_ring_bit_for_bit_and_the_rest_are_counted() {
        let mut r = Receiver::new(ReceiverConfig {
            payload_type: 122,
            encoding: Encoding::F32,
            channels: 1,
            sample_rate: 48_000,
            capacity_frames: 1024,
            used: ChannelSet::ALL,
        });
        let mut reader = r.reader();
        let counts = r.counts_reader();
        let sent: [f32; 8] = [
            3.0e38,
            -0.0,
            f32::MIN_POSITIVE,
            1.0 / 8_388_608.0 / 7.0,
            f32::NAN,
            f32::NEG_INFINITY,
            f32::from_bits(1),
            f32::from_bits(0x807f_ffff),
        ];
        let want: [u32; 8] = [
            3.0e38f32.to_bits(),
            0x8000_0000,
            f32::MIN_POSITIVE.to_bits(),
            (1.0f32 / 8_388_608.0 / 7.0).to_bits(),
            0,
            0,
            0,
            0x8000_0000,
        ];
        // The sender writes the raw patterns (no flush), as another
        // implementation might: build the payload by hand.
        let mut packet = Vec::new();
        Packetizer::new(122, Encoding::F32, 1, 9, 100).packet(1_000, &[0.0; 8], &mut packet);
        for (bytes, value) in packet[12..].as_chunks_mut::<4>().0.iter_mut().zip(sent) {
            bytes.copy_from_slice(&value.to_bits().to_be_bytes());
        }
        r.push(&packet, 0, None).unwrap();
        let mut out = [9f32; 8];
        reader.read(1_000, &mut out);
        assert_eq!(out.map(f32::to_bits), want);
        let c = counts.read();
        assert_eq!((c.packets, c.non_finite, c.subnormal), (1, 2, 2));
        // For a recording: as they came, and counted all the same.
        let mut kept = Receiver::new(ReceiverConfig::new(122, Encoding::F32, 1, 48_000, 1024));
        kept.keep_float_bits(true);
        kept.push(&packet, 0, None).unwrap();
        kept.reader().read(1_000, &mut out);
        assert_eq!(out.map(f32::to_bits), sent.map(f32::to_bits));
        let c = kept.counts();
        assert_eq!((c.packets, c.non_finite, c.subnormal), (1, 2, 2));
        // The same packet again: a duplicate, not counted again.
        r.push(&packet, 1_000_000, None).unwrap();
        let c = counts.read();
        assert_eq!(
            (c.packets, c.duplicates, c.non_finite, c.subnormal),
            (2, 1, 2, 2)
        );
        assert_eq!(r.counts(), c);
    }

    /// While channels are added and removed on a third thread, the thread
    /// that receives and the one that plays allocate and free nothing, and
    /// the channel kept all along is played bit for bit.
    #[test]
    fn channels_come_and_go_and_the_audio_threads_allocate_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        const CHANNELS: usize = 8;
        let counted = |work: &mut dyn FnMut()| {
            let before = EVENTS.with(Cell::get);
            COUNTING.with(|c| c.set(true));
            work();
            COUNTING.with(|c| c.set(false));
            EVENTS.with(Cell::get) - before
        };
        let mut config = ReceiverConfig::new(97, Encoding::L24, CHANNELS, 48_000, 4096);
        config.used = ChannelSet::of([3]);
        let mut r = Receiver::new(config);
        let mut packetizer = Packetizer::new(97, Encoding::L24, CHANNELS, 0x77, 0);
        // Channel 3 counts the frames; the others hold what it never does.
        let sample = |frame: u32| (frame % 4_000 + 1) as f32 / 8_192.0;
        let mut audio = vec![-0.5f32; FRAMES * CHANNELS];
        let mut packet = Vec::with_capacity(12 + 4 * audio.len());
        let mut push = move |r: &mut Receiver, n: u32| {
            for (index, frame) in audio.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
                frame[3] = sample(n * FRAMES as u32 + index as u32);
            }
            packetizer.packet(n * FRAMES as u32, &audio, &mut packet);
            r.push(&packet, i64::from(n) * 1_000_000, None).unwrap();
        };
        push(&mut r, 0);
        let done = Arc::new(AtomicBool::new(false));
        let taken = Arc::new(AtomicU32::new(1));
        let channels = r.channels();
        let asks = {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut turns = 0u32;
                while !done.load(Ordering::Acquire) {
                    for used in [&[3, 0, 7][..], &[3], &[1, 3], &[2, 3, 4, 5]] {
                        channels.set(ChannelSet::of(used.iter().copied())).unwrap();
                        turns += 1;
                    }
                }
                turns
            })
        };
        let plays = {
            let (done, taken) = (done.clone(), taken.clone());
            let mut reader = r.reader();
            std::thread::spawn(move || {
                let mut out = [0f32; FRAMES * CHANNELS];
                let mut played = 0u32;
                let events = counted(&mut || {
                    while !done.load(Ordering::Acquire) {
                        let n = taken.load(Ordering::Acquire) - 1;
                        reader.read(n * FRAMES as u32, &mut out);
                        for (index, frame) in out.as_chunks::<CHANNELS>().0.iter().enumerate() {
                            let want = sample(n * FRAMES as u32 + index as u32);
                            if frame[3].to_bits() != want.to_bits() {
                                // The writer may be a ring's length ahead.
                                assert!(taken.load(Ordering::Acquire) - n > 80);
                                break;
                            }
                            let other = |(c, s): (usize, &f32)| c == 3 || *s == 0.0 || *s == -0.5;
                            assert!(frame.iter().enumerate().all(other), "{frame:?}");
                        }
                        played += 1;
                    }
                });
                (events, played)
            })
        };
        let events = counted(&mut || {
            for n in 1..60_000u32 {
                push(&mut r, n);
                taken.store(n + 1, Ordering::Release);
            }
        });
        done.store(true, Ordering::Release);
        let (played_events, played) = plays.join().unwrap();
        assert_eq!((events, played_events), (0, 0));
        assert!(asks.join().unwrap() > 100 && played > 100);
        assert_eq!(r.counts().lost, 0);
    }

    /// Receiving L16, L24, L20, F32 (with NaN and subnormal samples in
    /// every packet) and AM824 allocates nothing once the first packet has
    /// been taken, with a counts reader polling on another thread all
    /// along. (The count is per thread: the receiving thread is the one
    /// measured.) For AM824 a status reader polls too, and every status
    /// reader is dropped mid-stream, one of them on the receiving thread:
    /// the board is the receiver's, so nothing is freed there.
    #[test]
    fn receiving_every_encoding_allocates_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        use std::sync::atomic::{AtomicBool, Ordering};
        for (encoding, pt) in [
            (Encoding::L16, 97),
            (Encoding::L24, 97),
            (Encoding::L20, 120),
            (Encoding::F32, 122),
            (Encoding::Am824, 121),
        ] {
            // AM824 is sent as whole AES3 signals: two of them here.
            let channels = if encoding == Encoding::Am824 { 4 } else { 3 };
            let mut r = Receiver::new(ReceiverConfig {
                payload_type: pt,
                encoding,
                channels,
                sample_rate: 48_000,
                capacity_frames: 4096,
                used: ChannelSet::ALL,
            });
            let mut packetizer = Packetizer::new(pt, encoding, channels, 0x77, 10);
            let mut audio = vec![0.25f32; FRAMES * channels];
            audio[0] = f32::NAN;
            audio[1] = f32::from_bits(1);
            let mut packet = Vec::with_capacity(12 + 4 * audio.len());
            packetizer.packet(0, &audio, &mut packet);
            r.push(&packet, 0, None).unwrap();
            let reader = r.counts_reader();
            let status = r.status_reader();
            assert_eq!(status.is_some(), encoding == Encoding::Am824);
            let mut held = status.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let started = Arc::new(AtomicBool::new(false));
            let poller = {
                let stop = stop.clone();
                let started = started.clone();
                std::thread::spawn(move || {
                    let mut reads = 0u64;
                    loop {
                        let _ = reader.try_read();
                        if let Some(status) = &status {
                            for k in 0..status.sequences() {
                                let _ = status.try_read(k);
                            }
                            for k in 0..status.pairs() {
                                let _ = status.pair(k);
                            }
                            // Dropped mid-stream, on this thread.
                            if reads == 10_000 {
                                break;
                            }
                        }
                        reads += 1;
                        started.store(true, Ordering::Release);
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    reads
                })
            };
            // The poller must be reading while the packets go in; on a
            // busy runner it may not have been scheduled yet.
            while !started.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let before = EVENTS.with(Cell::get);
            COUNTING.with(|c| c.set(true));
            for n in 1..2_000u32 {
                if n == 1_000 {
                    // The last status reader dropped on the receiving
                    // thread: a count goes down, nothing is freed.
                    held = None;
                }
                // Sent raw (no flush), as another implementation might.
                packetizer.packet(n * FRAMES as u32, &audio, &mut packet);
                if encoding == Encoding::F32 {
                    packet[12..16].copy_from_slice(&f32::NAN.to_bits().to_be_bytes());
                    packet[16..20].copy_from_slice(&1u32.to_be_bytes());
                }
                r.push(&packet, i64::from(n) * 1_000_000, None).unwrap();
            }
            COUNTING.with(|c| c.set(false));
            stop.store(true, Ordering::Relaxed);
            assert!(poller.join().unwrap() > 0);
            assert_eq!(
                EVENTS.with(Cell::get) - before,
                0,
                "{encoding:?}: push allocated"
            );
            let counts = r.counts();
            assert_eq!(counts.packets, 2_000, "{encoding:?}");
            let spoiled = if encoding == Encoding::F32 { 1_999 } else { 0 };
            assert_eq!((counts.non_finite, counts.subnormal), (spoiled, spoiled));
            assert!(held.is_none());
            if encoding == Encoding::Am824 {
                // Two signals, both playing: what was sent is heard.
                let am824 = counts.am824.expect("AM824 counts");
                assert!(am824.blocks > 0, "{am824:?}");
                assert_eq!(
                    (am824.muted_pairs, am824.parity_errors, am824.fallbacks),
                    (0, 0, 0),
                    "{am824:?}"
                );
            } else {
                assert!(counts.am824.is_none());
            }
        }
    }

    /// An AM824 stream from the packetizer: muted until both sequences of
    /// each signal have shown a good PCM block, then L24 bit for bit; the
    /// AES3 counts are published with the rest; after a reset every
    /// signal waits again.
    #[test]
    fn an_am824_stream_plays_once_its_channel_status_is_read() {
        use crate::am824::PairReason;
        let mut r = Receiver::new(ReceiverConfig {
            payload_type: 121,
            encoding: Encoding::Am824,
            channels: 2,
            sample_rate: 48_000,
            capacity_frames: 4096,
            used: ChannelSet::ALL,
        });
        let status = r.status_reader().expect("AM824");
        assert_eq!((status.sequences(), status.pairs()), (2, 1));
        assert_eq!(status.pair(0).reason, PairReason::Waiting);
        let counts = r.counts_reader();
        assert_eq!(counts.read().am824.map(|c| c.muted_pairs), Some(1));
        let mut packetizer = Packetizer::new(121, Encoding::Am824, 2, 0x77, 10);
        let audio: Vec<f32> = (0..FRAMES * 2)
            .map(|i| (i as f32 - 40.0) / 8_388_608.0)
            .collect();
        let mut packet = Vec::new();
        for n in 0..20u32 {
            packetizer.packet(n * FRAMES as u32, &audio, &mut packet);
            r.push(&packet, i64::from(n) * 1_000_000, None).unwrap();
        }
        assert_eq!(status.pair(0).reason, PairReason::Audio);
        assert!(status.read(0).expect("a block").valid());
        let am824 = counts.read().am824.expect("AM824 counts");
        assert_eq!(counts.read(), r.counts());
        assert_eq!((am824.muted_pairs, am824.fallbacks), (0, 0), "{am824:?}");
        assert!(am824.blocks >= 8, "{am824:?}");
        // The first block starts at frame 0: by the end of the second
        // packet's block it plays, and the last packet is exact.
        let mut out = vec![9f32; FRAMES * 2];
        r.reader().read(19 * FRAMES as u32, &mut out);
        assert_eq!(out, audio);
        r.reset();
        assert_eq!(status.pair(0).reason, PairReason::Waiting);
        let after = counts.read().am824.expect("AM824 counts");
        assert_eq!((after.muted_pairs, after.blocks), (1, am824.blocks));
        assert!(!status.is_retired());
    }

    /// C-1: a sender restarts (same SSRC) to lower timestamps; a
    /// straggler of the old stream, ahead of the new one, then arrives; the
    /// new stream carries ST 337 data. The straggler must not re-time the
    /// AES3 reading: none of the new stream reaches the ring as PCM, and no
    /// fallback is counted.
    #[test]
    fn an_am824_old_stream_straggler_lets_no_data_through() {
        use anyway_stream_proto::am824::Subframe;
        let mut r = Receiver::new(ReceiverConfig::new(121, Encoding::Am824, 2, 48_000, 4096));
        let audio = vec![0.5f32; FRAMES * 2];
        let mut packet = Vec::new();
        let mut old = Packetizer::new(121, Encoding::Am824, 2, 0x77, 1_000);
        let mut straggler = Vec::new();
        for n in 0..31i64 {
            let frame = 100_000 + n * FRAMES as i64;
            let _ = old.packet_at(frame, frame as u32, &audio, &mut packet);
            if n == 30 {
                straggler = packet.clone();
            } else {
                r.push(&packet, n * 1_000_000, None).unwrap();
            }
        }
        assert_eq!(
            r.counts().am824.unwrap().muted_pairs,
            0,
            "the old stream plays"
        );
        // The same sender, restarted: lower timestamps, ST 337 frame-mode
        // bursts at frame 10 of every block.
        let mut new = Packetizer::new(121, Encoding::Am824, 2, 0x77, 5_000);
        let set = |word: &mut [u8], data: u32| {
            let mut w = Subframe::from_bytes(word.try_into().unwrap());
            w.data = data;
            w.parity = (data.count_ones()
                + u32::from(w.validity)
                + u32::from(w.user)
                + u32::from(w.channel_status))
                % 2
                == 1;
            word.copy_from_slice(&w.to_bytes());
        };
        let start = 99_000i64;
        let packets = 40i64;
        for n in 0..packets {
            let frame = start + n * FRAMES as i64;
            let _ = new.packet_at(frame, frame as u32, &audio, &mut packet);
            for f in 0..FRAMES {
                let word = |s: usize| 12 + (f * 2 + s) * 4;
                match (frame + f as i64).rem_euclid(192) {
                    10 => {
                        set(&mut packet[word(0)..word(0) + 4], 0x96_f872);
                        set(&mut packet[word(1)..word(1) + 4], 0xa5_4e1f);
                    }
                    11 => {
                        set(&mut packet[word(0)..word(0) + 4], 2 << 13 | 0x1f);
                        set(&mut packet[word(1)..word(1) + 4], 0x400);
                    }
                    _ => {}
                }
            }
            r.push(&packet, (40 + n) * 1_000_000, None).unwrap();
            if n == 0 {
                assert_eq!(r.counts().sequence_restarts, 1);
                // The old stream's straggler, ahead of the new stream.
                r.push(&straggler, (40 + n) * 1_000_000, None).unwrap();
                assert_eq!(r.counts().old_stream, 1);
            }
        }
        let mut heard = vec![9f32; packets as usize * FRAMES * 2];
        r.reader().read(start as u32, &mut heard);
        assert!(heard.iter().all(|s| *s == 0.0), "data reached the ring");
        let am824 = r.counts().am824.unwrap();
        assert_eq!(am824.fallbacks, 0, "{am824:?}");
        assert!(am824.st337_bursts > 0, "{am824:?}");
    }

    /// A straggler of the old stream arrives while the restarted stream
    /// already plays PCM: it is stored as exact +0.0, never decoded, as
    /// the mute in force is the new stream's.
    #[test]
    fn an_am824_old_stream_straggler_is_stored_as_silence() {
        use crate::am824::PairReason;
        let mut r = Receiver::new(ReceiverConfig::new(121, Encoding::Am824, 2, 48_000, 4096));
        let audio = vec![0.5f32; FRAMES * 2];
        let mut packet = Vec::new();
        let mut old = Packetizer::new(121, Encoding::Am824, 2, 0x77, 1_000);
        let mut straggler = Vec::new();
        for n in 0..21i64 {
            let frame = 100_000 + n * FRAMES as i64;
            let _ = old.packet_at(frame, frame as u32, &audio, &mut packet);
            if n == 20 {
                straggler = packet.clone();
            } else {
                r.push(&packet, n * 1_000_000, None).unwrap();
            }
        }
        // Restarted to lower timestamps, and playing again.
        let mut new = Packetizer::new(121, Encoding::Am824, 2, 0x77, 5_000);
        for n in 0..20i64 {
            let frame = 98_000 + n * FRAMES as i64;
            let _ = new.packet_at(frame, frame as u32, &audio, &mut packet);
            r.push(&packet, (30 + n) * 1_000_000, None).unwrap();
        }
        let status = r.status_reader().unwrap();
        assert_eq!(status.pair(0).reason, PairReason::Audio);
        let before = r.counts().am824;
        let at = r
            .push(&straggler, 60_000_000, None)
            .unwrap()
            .expect("stored");
        assert_eq!(r.counts().old_stream, 1);
        let mut stored = vec![9f32; FRAMES * 2];
        r.reader().read(at, &mut stored);
        assert!(stored.iter().all(|s| s.to_bits() == 0), "{stored:?}");
        assert_eq!(r.counts().am824, before, "nothing counted");
        assert_eq!(status.pair(0).reason, PairReason::Audio);
    }

    #[test]
    fn other_encodings_have_no_aes3_state() {
        let r = Receiver::new(ReceiverConfig {
            payload_type: 97,
            encoding: Encoding::L24,
            channels: 2,
            sample_rate: 48_000,
            capacity_frames: 4096,
            used: ChannelSet::ALL,
        });
        assert!(r.status_reader().is_none());
        assert!(r.counts().am824.is_none());
    }

    /// A straggler from before a restart that arrives twice: stored both
    /// times, its replaced samples counted once.
    #[test]
    fn an_old_stream_f32_packet_that_comes_twice_is_counted_once() {
        let mut r = Receiver::new(ReceiverConfig {
            payload_type: 122,
            encoding: Encoding::F32,
            channels: 1,
            sample_rate: 48_000,
            capacity_frames: 4096,
            used: ChannelSet::ALL,
        });
        // A packet of 48 frames whose first sample is a NaN, written raw.
        let packet = |sequence: u16, timestamp: u32| {
            let mut out = Vec::new();
            Packetizer::new(122, Encoding::F32, 1, 7, sequence).packet(
                timestamp,
                &[0.5; FRAMES],
                &mut out,
            );
            out[12..16].copy_from_slice(&f32::NAN.to_bits().to_be_bytes());
            out
        };
        let mut at = 0i64;
        let mut push = |r: &mut Receiver, p: Vec<u8>| {
            at += 1_000_000;
            r.push(&p, at, None).unwrap();
        };
        // The old stream: packets 0 to 9, packet 5 held back.
        for n in (0..10u16).filter(|n| *n != 5) {
            push(&mut r, packet(100 + n, u32::from(n) * 48));
        }
        // A restart with new numbers, then the old packet 5, twice.
        for n in 0..5u16 {
            push(&mut r, packet(30_000 + n, 1_000 + u32::from(n) * 48));
        }
        push(&mut r, packet(105, 5 * 48));
        push(&mut r, packet(105, 5 * 48));
        let counts = r.counts();
        assert_eq!((counts.restarts(), counts.old_stream), (1, 2), "{counts:?}");
        assert_eq!(counts.packets, 16);
        assert_eq!(counts.non_finite, 15, "the second copy not counted again");
    }

    /// L20 at 3 channels and an odd frame count: the last byte half used
    /// (RFC 3190 clause 4), taken; a stray byte, refused.
    #[test]
    fn l20_payloads_with_a_half_used_last_byte_are_taken() {
        let mut r = Receiver::new(ReceiverConfig {
            payload_type: 120,
            encoding: Encoding::L20,
            channels: 3,
            sample_rate: 48_000,
            capacity_frames: 1024,
            used: ChannelSet::ALL,
        });
        let mut reader = r.reader();
        let audio: Vec<f32> = (0..3 * 5).map(|i| (i as f32 - 7.0) / 524_288.0).collect();
        let mut packet = Vec::new();
        Packetizer::new(120, Encoding::L20, 3, 9, 100).packet(2_000, &audio, &mut packet);
        assert_eq!(packet.len(), 12 + 38, "5 frames of 60 bits");
        assert_eq!(r.push(&packet, 0, None).unwrap(), Some(2_000));
        let mut out = vec![1f32; audio.len()];
        reader.read(2_000, &mut out);
        assert_eq!(out, audio);
        packet.push(0);
        assert_eq!(r.push(&packet, 1_000_000, None).unwrap(), None);
        assert_eq!(r.stats().rejected, 1);
    }

    /// Real packets, each followed by one changed from a fixed seed in one
    /// to four places (any byte, the header's counts and flags included;
    /// the packet cut, lengthened or emptied): none panics, each is taken
    /// or refused, and the stream is read throughout.
    #[test]
    fn hostile_packets_are_refused_or_taken_without_a_panic() {
        let mut seed: u64 = 0x5eed_0e7e;
        let mut next = move || {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            seed.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let mut r = receiver();
        let mut reader = r.reader();
        let mut out = vec![0f32; FRAMES * CHANNELS];
        let mut pushed = 0u64;
        for (n, real) in packets(1_000, 3_000).into_iter().enumerate() {
            let mut changed = real.clone();
            for _ in 0..1 + next() % 4 {
                let at = (next() as usize) % (changed.len() + 1);
                match next() % 6 {
                    0 if at < changed.len() => changed[at] = next() as u8,
                    1 if at < changed.len().min(12) => changed[at] = 0xff,
                    2 => changed.truncate(at),
                    3 => changed.extend((0..next() % 2000).map(|_| next() as u8)),
                    4 => changed.clear(),
                    _ if at < changed.len() => changed[at] ^= 1 << (next() % 8),
                    _ => {}
                }
            }
            for packet in [&real, &changed] {
                let _ = r.push(packet, n as i64 * 1_000_000, None);
                pushed += 1;
            }
            reader.read(1_000 + (n * FRAMES) as u32, &mut out);
        }
        let counts = r.counts();
        assert!(counts.packets + counts.rejected <= pushed);
        assert!(counts.packets >= 3_000);
    }

    fn check(receiver: &Receiver, from: u32, frames: usize, missing: &[u32]) {
        let mut out = vec![9.0f32; frames * CHANNELS];
        receiver.reader().read(from, &mut out);
        for (i, frame) in out.as_chunks::<CHANNELS>().0.iter().enumerate() {
            let at = from.wrapping_add(i as u32);
            let expect = if missing.contains(&at) {
                0.0
            } else {
                value(at)
            };
            assert_eq!(*frame, [expect, -expect], "frame {at}");
        }
    }

    #[test]
    fn plays_back_in_order_across_timestamp_and_sequence_wrap() {
        let start = u32::MAX - 100;
        let mut r = receiver();
        for (i, p) in packets(start, 10).iter().enumerate() {
            r.push(p, i as i64 * 1_000_000, None).unwrap();
        }
        check(&r, start, 10 * FRAMES, &[]);
        let stats = r.stats();
        assert_eq!((stats.packets, stats.lost, stats.reordered), (10, 0, 0));
        assert!(stats.jitter_ns < 1.0);
        assert_eq!(r.head(), Some(start.wrapping_add(480)));
    }

    #[test]
    fn push_says_which_packets_it_took() {
        let mut r = receiver();
        let ours = packets(1000, 3);
        assert_eq!(r.push(&ours[0], 0, None), Ok(Some(1000)));
        assert_eq!(r.push(&ours[2], 0, None), Ok(Some(1096)));
        // A late one fills its place and is still this sender's.
        assert_eq!(r.push(&ours[1], 0, None), Ok(Some(1048)));
        // Another sender's is not taken.
        let theirs = packets_from(0x9999, 500_000, 1, 0.5);
        assert_eq!(r.push(&theirs[0], 0, None), Ok(None));
        // Nor is one too old for the ring to hold.
        let stale = packets(1000u32.wrapping_sub(48_000), 1);
        assert_eq!(r.push(&stale[0], 0, None), Ok(None));
    }

    fn packets_from(ssrc: u32, start: u32, count: usize, scale: f32) -> Vec<Vec<u8>> {
        let mut packetizer = Packetizer::new(97, Encoding::L24, CHANNELS, ssrc, 7);
        (0..count)
            .map(|p| {
                let first = start.wrapping_add((p * FRAMES) as u32);
                let audio = vec![scale; FRAMES * CHANNELS];
                let mut out = Vec::new();
                packetizer.packet(first, &audio, &mut out);
                out
            })
            .collect()
    }

    #[test]
    fn a_second_sender_on_the_same_address_is_ignored() {
        let ours = packets(1000, 200);
        let theirs = packets_from(0x9999, 500_000, 200, 0.5);
        let mut r = receiver();
        for (a, b) in ours.iter().zip(&theirs) {
            r.push(a, 0, None).unwrap();
            r.push(b, 0, None).unwrap();
        }
        let stats = r.stats();
        assert_eq!((stats.packets, stats.lost, stats.reordered), (200, 0, 0));
        assert_eq!(stats.other_senders, 200);
        check(&r, 1000 + 190 * FRAMES as u32, 10 * FRAMES, &[]);
    }

    #[test]
    fn a_sender_that_restarts_with_a_new_identity_is_followed() {
        let mut r = receiver();
        for p in packets(1000, 5) {
            r.push(&p, 0, None).unwrap();
        }
        for p in packets_from(0x9999, 500_000, RESTART_AFTER as usize + 10, 0.5) {
            r.push(&p, 0, None).unwrap();
        }
        let newest = 500_000 + (RESTART_AFTER + 9) * FRAMES as u32;
        let mut out = vec![9.0f32; FRAMES * CHANNELS];
        r.reader().read(newest, &mut out);
        assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-6), "{out:?}");
    }

    #[test]
    fn reordered_packets_land_in_place() {
        let all = packets(1000, 6);
        let mut r = receiver();
        for i in [0, 2, 1, 5, 4, 3] {
            r.push(&all[i], 0, None).unwrap();
        }
        check(&r, 1000, 6 * FRAMES, &[]);
        let stats = r.stats();
        assert_eq!((stats.lost, stats.reordered), (0, 3));
    }

    #[test]
    fn a_lost_packet_is_silence_and_counted() {
        let all = packets(1000, 5);
        let mut r = receiver();
        for i in [0, 1, 3, 4] {
            r.push(&all[i], 0, None).unwrap();
        }
        let missing: Vec<u32> = (1096..1144).collect();
        check(&r, 1000, 5 * FRAMES, &missing);
        assert_eq!(r.stats().lost, 1);
    }

    #[test]
    fn reading_ahead_of_the_stream_underruns() {
        let all = packets(1000, 2);
        let mut r = receiver();
        r.push(&all[0], 0, None).unwrap();
        let mut reader = r.reader();
        let mut out = vec![9.0f32; 2 * FRAMES * CHANNELS];
        reader.read(1000, &mut out);
        assert!(out[FRAMES * CHANNELS..].iter().all(|&s| s == 0.0));
        assert_eq!(reader.underrun_frames(), FRAMES as u64);
        // The late packet still lands, for a reader that asks again.
        r.push(&all[1], 0, None).unwrap();
        check(&r, 1000, 2 * FRAMES, &[]);
    }

    #[test]
    fn old_audio_is_never_replayed() {
        let mut r = receiver();
        let capacity = r.capacity_frames() as u32;
        r.push(&packets(1000, 1)[0], 0, None).unwrap();
        // A jump of several ring lengths: the slot is reused.
        let later = 1000 + 3 * capacity;
        r.push(&packets(later, 1)[0], 0, None).unwrap();
        check(&r, later, FRAMES, &[]);
        let mut reader = r.reader();
        let mut out = vec![9.0f32; FRAMES * CHANNELS];
        reader.read(later - capacity, &mut out);
        assert!(out.iter().all(|&s| s == 0.0), "the gap is silent");
        reader.read(1000, &mut out);
        assert!(out.iter().all(|&s| s == 0.0), "beyond the ring is silent");
    }

    /// What was sent before a pause goes when the sender carries on with the
    /// next timestamp; not for a network that stood still for a while, whose
    /// packets come all at once. No loss and no restart is counted.
    #[test]
    fn what_was_sent_before_a_pause_is_forgotten() {
        for (stood_ms, forgotten) in [(100, false), (600, false), (1_000, true), (60_000, true)] {
            let mut r = receiver();
            let all = packets(1000, 12);
            let period = FRAMES as i64 * 1_000_000_000 / 48_000;
            for (n, p) in all.iter().enumerate() {
                let stood = if n >= 6 { stood_ms * 1_000_000 } else { 0 };
                r.push(p, n as i64 * period + stood, None).unwrap();
            }
            let resumed = 1000 + 6 * FRAMES as u32;
            let from = if forgotten { resumed } else { 1000 };
            assert_eq!(r.reader().stream_from(), Some(from), "{stood_ms} ms");
            check(&r, from, (resumed + 6 * FRAMES as u32 - from) as usize, &[]);
            assert_eq!((r.counts().lost, r.counts().restarts()), (0, 0));
        }
    }

    /// While another sender's packets come, nobody begins with what the ring
    /// holds: it may be the last of a sender that is gone. An intruder beside
    /// the stream's own sender stops nobody for long.
    #[test]
    fn nobody_begins_with_the_audio_of_a_sender_being_replaced() {
        let mut r = receiver();
        for p in packets(1000, 5) {
            r.push(&p, 0, None).unwrap();
        }
        let reader = r.reader();
        assert_eq!(reader.held_from(), Some(1000));
        let strangers = packets_from(0x9999, 500_000, RESTART_AFTER as usize, 0.5);
        r.push(&strangers[0], 0, None).unwrap();
        assert_eq!(reader.held_from(), None);
        r.push(&packets(1000, 6)[5], 0, None).unwrap();
        assert_eq!(reader.held_from(), Some(1000), "its own again");
        for (n, p) in strangers.iter().enumerate() {
            assert!(n == 0 || reader.held_from().is_none());
            r.push(p, 0, None).unwrap();
        }
        let taken = 500_000 + (RESTART_AFTER - 1) * FRAMES as u32;
        assert_eq!(reader.held_from(), Some(taken), "the new sender's");
    }

    #[test]
    fn a_restarted_sender_is_picked_up() {
        let mut r = receiver();
        for p in packets(5_000_000, 4) {
            r.push(&p, 0, None).unwrap();
        }
        // New timestamps far behind the old ones.
        let restarted = packets(1000, RESTART_AFTER as usize + 4);
        for p in &restarted {
            r.push(p, 0, None).unwrap();
        }
        assert_eq!(r.stats().too_late, RESTART_AFTER as u64);
        let resumed = 1000 + RESTART_AFTER * FRAMES as u32;
        check(&r, resumed, 4 * FRAMES, &[]);
    }

    #[test]
    fn rejects_what_does_not_belong() {
        let mut r = receiver();
        let mut wrong_type = packets(1000, 1).remove(0);
        wrong_type[1] = 96;
        r.push(&wrong_type, 0, None).unwrap();
        let mut ragged = packets(1000, 1).remove(0);
        ragged.pop();
        r.push(&ragged, 0, None).unwrap();
        assert_eq!(r.stats().rejected, 2);
        assert_eq!(r.stats().packets, 0);
        assert!(r.push(&[0u8; 4], 0, None).is_err());
    }

    /// One packet of `FRAMES` frames from `ssrc` with this sequence
    /// number and timestamp.
    fn packet(ssrc: u32, sequence: u16, timestamp: u32) -> Vec<u8> {
        let mut out = Vec::new();
        Packetizer::new(97, Encoding::L24, CHANNELS, ssrc, sequence).packet(
            timestamp,
            &[0.25; FRAMES * CHANNELS],
            &mut out,
        );
        out
    }

    /// Pushes packets given as (sequence, timestamp) from one sender.
    fn push_all(r: &mut Receiver, packets: &[(u16, u32)]) {
        for &(sequence, timestamp) in packets {
            r.push(&packet(0x1234, sequence, timestamp), 0, None)
                .unwrap();
        }
    }

    fn in_order(first_sequence: u16, first_timestamp: u32, count: u16) -> Vec<(u16, u32)> {
        (0..count)
            .map(|i| {
                (
                    first_sequence.wrapping_add(i),
                    first_timestamp.wrapping_add(i as u32 * FRAMES as u32),
                )
            })
            .collect()
    }

    #[test]
    fn packets_missed_while_the_machine_slept_are_not_lost_and_a_restart_still_is_one() {
        let mut r = receiver();
        push_all(&mut r, &in_order(10, 1000, 5));
        r.note_sleep(0);
        // Two seconds of 1 ms packets sent while asleep, then on as before.
        let back = in_order(15 + 2000, 1000 + (5 + 2000) * FRAMES as u32, 5);
        push_all(&mut r, &back);
        let counts = r.counts();
        assert_eq!((counts.lost, counts.slept, counts.restarts()), (0, 2000, 0));
        assert_eq!(r.stats().lost, 0);
        // Only the first packet after it: a later gap is loss again.
        push_all(
            &mut r,
            &in_order(15 + 2000 + 7, 1000 + (5 + 2007) * FRAMES as u32, 1),
        );
        assert_eq!((r.counts().lost, r.counts().slept), (2, 2000));
        // A sender that restarted meanwhile is a restart.
        r.note_sleep(0);
        push_all(&mut r, &in_order(40_000, 77, 3));
        assert_eq!(r.counts().sequence_restarts, 1);
        assert_eq!(r.counts().slept, 2000);
    }

    /// A stream numbered from its clock
    /// ([`crate::send_session::SendConfig::numbered`]) whose clock steps back
    /// sends numbers and timestamps it sent before, with other audio. What
    /// comes is what is held: at once within the ring, and further back
    /// after the 50 packets that show the stream has moved.
    #[test]
    fn numbers_that_come_again_after_a_clock_stepped_back_bring_their_new_audio() {
        let line = |r: &mut Receiver, n: u32, level: f32| {
            let mut out = Vec::new();
            Packetizer::new(97, Encoding::L24, CHANNELS, 0x1234, n as u16).packet(
                n * FRAMES as u32,
                &[level; FRAMES * CHANNELS],
                &mut out,
            );
            r.push(&out, 0, None).unwrap()
        };
        for (back, missed) in [(150u32, 0), (300, 0), (5_000, 50), (66_000, 50)] {
            let mut r = Receiver::new(ReceiverConfig {
                payload_type: 97,
                encoding: Encoding::L24,
                channels: CHANNELS,
                sample_rate: 48_000,
                capacity_frames: 16_384,
                used: ChannelSet::ALL,
            });
            let mut reader = r.reader();
            for n in 70_000..71_000 {
                line(&mut r, n, 0.25);
            }
            let from = 71_000 - back;
            for n in from..from + 100 {
                line(&mut r, n, 0.5);
            }
            let mut out = [0f32; FRAMES * CHANNELS];
            for n in from + missed..from + 100 {
                reader.read(n * FRAMES as u32, &mut out);
                assert!(out.iter().all(|s| *s == 0.5), "{back} back, packet {n}");
            }
        }
    }

    /// Packets queued on the socket before the sleep are read first, after
    /// it is noticed: they continue the stream, and the gap after them is
    /// still the sleep's.
    #[test]
    fn packets_queued_before_a_sleep_leave_the_gap_after_them_to_it() {
        let mut r = receiver();
        let at = |r: &mut Receiver, (sequence, timestamp): (u16, u32), arrival: i64| {
            r.push(&packet(0x1234, sequence, timestamp), arrival, None)
                .unwrap()
        };
        for (k, p) in in_order(10, 1000, 5).into_iter().enumerate() {
            at(&mut r, p, k as i64 * 1_000_000);
        }
        // Noticed at 10 ms (local time stops while asleep); three more
        // queued from before it, stamped 5 to 7 ms; then the gap.
        r.note_sleep(10_000_000);
        for (k, p) in in_order(15, 1000 + 5 * FRAMES as u32, 3)
            .into_iter()
            .enumerate()
        {
            at(&mut r, p, (5 + k as i64) * 1_000_000);
        }
        let back = in_order(18 + 2000, 1000 + (8 + 2000) * FRAMES as u32, 3);
        for (k, p) in back.into_iter().enumerate() {
            at(&mut r, p, (11 + k as i64) * 1_000_000);
        }
        let counts = r.counts();
        assert_eq!((counts.lost, counts.slept, counts.restarts()), (0, 2000, 0));
        assert_eq!(r.stats().lost, 0);
    }

    /// After a real suspend the kernel's arrival stamps of the queued
    /// packets are older than the read by the whole sleep, and `net`
    /// replaces them with the time of the read: they look as fresh as the
    /// first packet after the sleep. The sleep ends at the first gap, not
    /// at the first packet stamped after it was noticed.
    #[test]
    fn packets_queued_before_a_sleep_and_stamped_when_read_leave_the_gap_to_it() {
        let mut r = receiver();
        let at = |r: &mut Receiver, (sequence, timestamp): (u16, u32), arrival: i64| {
            r.push(&packet(0x1234, sequence, timestamp), arrival, None)
                .unwrap()
        };
        for (k, p) in in_order(10, 1000, 5).into_iter().enumerate() {
            at(&mut r, p, k as i64 * 1_000_000);
        }
        r.note_sleep(10_000_000);
        // Three queued from before it, each stamped when read: after it
        // was noticed.
        for (k, p) in in_order(15, 1000 + 5 * FRAMES as u32, 3)
            .into_iter()
            .enumerate()
        {
            at(&mut r, p, 10_000_000 + k as i64 * 1_000);
        }
        let back = in_order(18 + 2000, 1000 + (8 + 2000) * FRAMES as u32, 3);
        for (k, p) in back.into_iter().enumerate() {
            at(&mut r, p, (11 + k as i64) * 1_000_000);
        }
        let counts = r.counts();
        assert_eq!((counts.lost, counts.slept, counts.restarts()), (0, 2000, 0));
        assert_eq!(r.stats().lost, 0);
        // The sleep is over once its gap is counted: a later one is loss.
        at(
            &mut r,
            (18 + 2000 + 3 + 4, 1000 + (8 + 2000 + 3 + 4) * FRAMES as u32),
            20_000_000,
        );
        assert_eq!((r.counts().lost, r.counts().slept), (4, 2000));
        // As it is after a restart: the restart ends the sleep.
        r.note_sleep(30_000_000);
        at(&mut r, (40_000, 77), 31_000_000);
        at(&mut r, (40_003, 77 + 3 * FRAMES as u32), 32_000_000);
        assert_eq!(r.counts().sequence_restarts, 1);
        assert_eq!((r.counts().lost, r.counts().slept), (6, 2000));
    }

    /// A sleep short enough for the socket's buffer to hold every packet
    /// sent during it leaves no gap: the stream continuing for more than a
    /// second after it was noticed ends it, so that a loss much later is
    /// loss, not the sleep's.
    #[test]
    fn a_sleep_with_no_gap_is_over_once_the_stream_has_continued_a_second() {
        let mut r = receiver();
        let at = |r: &mut Receiver, (sequence, timestamp): (u16, u32), arrival: i64| {
            r.push(&packet(0x1234, sequence, timestamp), arrival, None)
                .unwrap()
        };
        for (k, p) in in_order(10, 1000, 5).into_iter().enumerate() {
            at(&mut r, p, k as i64 * 1_000_000);
        }
        r.note_sleep(10_000_000);
        // 2 s of packets continuing it, 1 ms apart, then 5 lost.
        for (k, p) in in_order(15, 1000 + 5 * FRAMES as u32, 2000)
            .into_iter()
            .enumerate()
        {
            at(&mut r, p, 10_000_000 + k as i64 * 1_000_000);
        }
        at(
            &mut r,
            (15 + 2000 + 5, 1000 + (5 + 2000 + 5) * FRAMES as u32),
            2_020_000_000,
        );
        assert_eq!((r.counts().lost, r.counts().slept), (5, 0));
        assert_eq!(r.stats().lost, 5);
    }

    /// Away 49 s (a Mac's adapter pull): 49,000 packets sent meanwhile,
    /// more than half the sequence numbers, so the old count would take
    /// every packet after the return as reordered until the numbers came
    /// round (16,483 so counted on a Mac). The return starts it afresh.
    #[test]
    fn a_long_away_does_not_count_the_packets_after_it_reordered() {
        let mut r = receiver();
        push_all(&mut r, &in_order(10, 1000, 5));
        r.note_away(0);
        r.note_away(0);
        let back = 15u16.wrapping_add(49_000);
        push_all(
            &mut r,
            &in_order(back, 1000 + (5 + 49_000) * FRAMES as u32, 100),
        );
        let stats = r.stats();
        assert_eq!((stats.reordered, stats.lost), (0, 0), "{stats:?}");
        // A later gap is loss again.
        push_all(
            &mut r,
            &in_order(
                back.wrapping_add(107),
                1000 + (5 + 49_107) * FRAMES as u32,
                1,
            ),
        );
        assert_eq!(r.stats().lost, 7);
    }

    #[test]
    fn a_stream_that_returns_after_it_stopped_does_not_count_the_gap_as_lost() {
        let mut r = receiver();
        let at = |r: &mut Receiver, (s, t): (u16, u32), ms: i64| {
            r.push(&packet(0x1234, s, t), ms * 1_000_000, None).unwrap();
        };
        for (i, p) in in_order(10, 1000, 5).into_iter().enumerate() {
            at(&mut r, p, i as i64);
        }
        // Silent for 22.5 s, the numbers carried on as if no time passed.
        let n = 22_500u16;
        let back = in_order(15 + n, 1000 + (5 + n as u32) * FRAMES as u32, 3);
        for (i, p) in back.into_iter().enumerate() {
            at(&mut r, p, 22_504 + i as i64);
        }
        let c = r.counts();
        assert_eq!((c.lost, c.sender_away, c.restarts()), (0, 22_500, 0));
        assert_eq!(r.stats().lost, 0);
        // Real loss in the running stream is loss.
        at(
            &mut r,
            (15 + n + 3 + 2, 1000 + (5 + n as u32 + 5) * FRAMES as u32),
            22_600,
        );
        assert_eq!((r.counts().lost, r.counts().sender_away), (2, 22_500));
        assert_eq!(r.stats().lost, 2);
        // A quiet of under 5 s is not a stop: its gap is loss.
        // (And the window after the return is closed: the gap just above
        // was loss too.)
        at(
            &mut r,
            (15 + n + 3 + 4, 1000 + (5 + n as u32 + 7) * FRAMES as u32),
            26_000,
        );
        assert_eq!(r.counts().lost, 3);
    }

    #[test]
    fn a_stop_of_more_than_a_sequence_wrap_is_counted_from_the_timestamps() {
        let mut r = receiver();
        let at = |r: &mut Receiver, n: u32, ms: i64| {
            r.push(
                &packet(0x1234, n as u16, 1000 + n * FRAMES as u32),
                ms * 1_000_000,
                None,
            )
            .unwrap();
        };
        at(&mut r, 0, 0);
        at(&mut r, 1, 1);
        at(&mut r, 70_002, 70_003);
        let c = r.counts();
        assert_eq!((c.lost, c.sender_away, c.restarts()), (0, 70_000, 0));
        // The first packet back ends the window: a gap right after is loss.
        at(&mut r, 70_004, 70_004);
        assert_eq!((r.counts().lost, r.counts().sender_away), (1, 70_000));
    }

    #[test]
    fn a_cause_noticed_just_after_the_first_packet_back_takes_the_gap() {
        let mut r = receiver();
        let at = |r: &mut Receiver, n: u32, ms: i64| {
            r.push(
                &packet(0x1234, n as u16, 1000 + n * FRAMES as u32),
                ms * 1_000_000,
                None,
            )
            .unwrap();
        };
        at(&mut r, 0, 0);
        at(&mut r, 1, 1);
        at(&mut r, 8_002, 8_002);
        assert_eq!(r.counts().sender_away, 8_000);
        r.note_away(8_300_000_000);
        let c = r.counts();
        assert_eq!((c.sender_away, c.away, c.lost), (0, 8_000, 0));
    }

    #[test]
    fn packets_missed_while_the_interface_was_away_are_counted_apart() {
        let mut r = receiver();
        push_all(&mut r, &in_order(10, 1000, 5));
        r.note_away(0);
        // Back 3 s later: 3000 packets sent meanwhile.
        r.note_away(0);
        push_all(
            &mut r,
            &in_order(15 + 3000, 1000 + (5 + 3000) * FRAMES as u32, 5),
        );
        let counts = r.counts();
        assert_eq!(
            (counts.lost, counts.slept, counts.away, counts.restarts()),
            (0, 0, 3000, 0)
        );
        assert_eq!(r.stats().lost, 0);
        // A later gap is loss.
        push_all(
            &mut r,
            &in_order(15 + 3000 + 7, 1000 + (5 + 3007) * FRAMES as u32, 1),
        );
        assert_eq!((r.counts().lost, r.counts().away), (2, 3000));
    }

    #[test]
    fn loss_is_sequence_numbers_skipped_with_the_timestamps_moving_on_alike() {
        let mut r = receiver();
        let mut packets = in_order(65_000, 1000, 10);
        // 1,284 packets lost across the sequence wrap, as Cielo saw.
        packets.extend(in_order(
            65_010u16.wrapping_add(1284),
            1000 + (10 + 1284) * 48,
            10,
        ));
        push_all(&mut r, &packets);
        let counts = r.counts();
        assert_eq!(counts.lost, 1284);
        assert_eq!(counts.restarts(), 0);
        assert_eq!(r.stats().lost, 1284, "the old count agrees on loss");
        assert_eq!(counts_reader_now(&r), counts);
    }

    fn counts_reader_now(r: &Receiver) -> ReceiveCounts {
        r.counts_reader().read()
    }

    #[test]
    fn a_new_sequence_base_is_a_restart_not_loss() {
        // The old count takes a jump of 20,000 as 20,000 lost.
        let mut r = receiver();
        let mut packets = in_order(100, 1000, 10);
        packets.extend(in_order(20_110, 1000 + 20 * 48, 10));
        push_all(&mut r, &packets);
        let counts = r.counts();
        assert_eq!((counts.lost, counts.sequence_restarts), (0, 1));
        assert_eq!(counts.reordered, 0);
        assert_eq!(r.stats().lost, 20_000, "the old count, unchanged");

        // Behind: the old count takes every packet after it as reordered,
        // and wipes out the loss counted before.
        let mut r = receiver();
        let mut packets = in_order(30_000, 1000, 10);
        packets.extend(in_order(30_012, 1000 + 12 * 48, 10)); // 2 lost
        packets.extend(in_order(5_000, 1000 + 40 * 48, 10));
        push_all(&mut r, &packets);
        let counts = r.counts();
        assert_eq!(
            (counts.lost, counts.reordered, counts.sequence_restarts),
            (2, 0, 1)
        );
        let old = r.stats();
        assert_eq!(
            (old.lost, old.reordered),
            (0, 10),
            "the old counts, unchanged"
        );
    }

    #[test]
    fn timestamps_that_jump_with_the_sequence_in_order_are_a_restart() {
        // Anyway Stream's own sender, after a stall, rejoins with the next
        // sequence number and the timestamp of now.
        let mut r = receiver();
        let mut packets = in_order(7, 1000, 10);
        packets.extend(in_order(17, 1000 + 260 * 48, 10));
        push_all(&mut r, &packets);
        let counts = r.counts();
        assert_eq!((counts.lost, counts.timestamp_jumps), (0, 1));
        assert_eq!(counts.restarts(), 1);
    }

    #[test]
    fn a_new_sender_is_counted_as_a_change_of_ssrc() {
        let mut r = receiver();
        push_all(&mut r, &in_order(10, 1000, 5));
        for (sequence, timestamp) in in_order(40_000, 9000, RESTART_AFTER as u16 + 5) {
            r.push(&packet(0x9999, sequence, timestamp), 0, None)
                .unwrap();
        }
        let counts = r.counts();
        assert_eq!(
            (counts.ssrc_changes, counts.lost, counts.restarts()),
            (1, 0, 1)
        );
        assert_eq!(counts.other_senders, RESTART_AFTER as u64);
    }

    #[test]
    fn every_way_of_forgetting_the_stream_is_one_restart_told_to_playout() {
        let mut r = receiver();
        let mut reader = r.reader();
        push_all(&mut r, &in_order(10, 100_000, 5));
        // A new sender: once.
        for (sequence, timestamp) in in_order(40_000, 200_000, RESTART_AFTER as u16) {
            r.push(&packet(0x9999, sequence, timestamp), 0, None)
                .unwrap();
        }
        assert_eq!((r.counts().restarts(), reader.restarts().0), (1, 1));
        // The host forgets it.
        r.reset();
        assert_eq!((r.counts().resets, r.counts().restarts()), (1, 2));
        assert_eq!(reader.restarts().0, 2);
        // A run of packets of this stream, too old to store.
        r.push(&packet(0x9999, 500, 300_000), 0, None).unwrap();
        let old: Vec<_> = (0..RESTART_AFTER)
            .map(|k| {
                (
                    500u16.wrapping_sub(2_000 + k as u16),
                    300_000 - 48 * (2_000 + k),
                )
            })
            .collect();
        for &(sequence, timestamp) in &old {
            r.push(&packet(0x9999, sequence, timestamp), 0, None)
                .unwrap();
        }
        let counts = r.counts();
        assert_eq!(counts.too_late, RESTART_AFTER as u64, "{counts:?}");
        assert_eq!((counts.resets, reader.restarts().0), (2, 3), "{counts:?}");
        assert_eq!(counts.restarts(), 3);
    }

    #[test]
    fn a_duplicate_of_a_late_packet_long_after_is_a_duplicate_not_late_again() {
        // A ring of 65,536 frames: 1,365 packets, more than the 1,024
        // sequence numbers remembered.
        let mut r = Receiver::new(ReceiverConfig {
            capacity_frames: 65_536,
            ..receiver().config
        });
        let reader = r.reader();
        let all = in_order(100, 1000, 1200);
        push_all(&mut r, &all[..5]);
        push_all(&mut r, &all[6..10]);
        reader.mark_played(all[9].1);
        // 5 comes after it was played.
        push_all(&mut r, &all[5..6]);
        push_all(&mut r, &all[10..]);
        // And again, 1.1 s later: still in the ring.
        push_all(&mut r, &all[5..6]);
        let counts = r.counts();
        assert_eq!((counts.late, counts.late_frames), (1, 48), "{counts:?}");
        assert_eq!(
            (counts.duplicates, counts.reordered, counts.lost),
            (1, 1, 0)
        );
        assert_eq!(reader.arrived_late_frames(), 48);
    }

    #[test]
    fn a_jump_back_past_the_ring_is_one_restart_told_once() {
        let mut r = receiver();
        let mut reader = r.reader();
        push_all(&mut r, &in_order(10, 1_000_000, 10));
        // The sequence goes on; the timestamps jump far back, and every
        // packet is too old to store until the receiver lets go.
        push_all(&mut r, &in_order(20, 100_000, RESTART_AFTER as u16 + 5));
        let counts = r.counts();
        assert_eq!(
            (counts.timestamp_jumps, counts.resets),
            (1, 0),
            "{counts:?}"
        );
        assert_eq!(counts.restarts(), 1);
        assert_eq!(reader.restarts().0, 1);
        assert_eq!(counts.too_late, RESTART_AFTER as u64);
    }

    #[test]
    fn duplicates_are_neither_reordered_nor_found_loss() {
        let mut r = receiver();
        let all = in_order(65_530, 1000, 12);
        let mut packets = all[..4].to_vec();
        packets.push(all[5]); // 4 is late
        packets.push(all[5]); // a duplicate
        packets.push(all[4]); // 4 arrives
        packets.push(all[2]); // a duplicate, out of order
        packets.extend(&all[6..]);
        packets.push(all[11]);
        push_all(&mut r, &packets);
        let counts = r.counts();
        assert_eq!(
            (counts.lost, counts.reordered, counts.duplicates),
            (0, 1, 3)
        );
        // The old counts take the late one and each duplicate as reordered.
        assert_eq!(r.stats().reordered, 4);
    }

    /// Pushes `count` packets from `first` (sequence and frame index),
    /// skipping the indices in `skip`.
    fn push_run(r: &mut Receiver, sequence: u16, index: u64, count: u64, skip: &[u64]) {
        for i in (index..index + count).filter(|i| !skip.contains(i)) {
            let seq = sequence.wrapping_add((i - index) as u16);
            let ts = 1000u32.wrapping_add((i * FRAMES as u64) as u32);
            r.push(&packet(0x1234, seq, ts), 0, None).unwrap();
        }
    }

    #[test]
    fn an_outage_of_any_length_is_loss_not_a_restart() {
        // 40 s is past what a signed 16-bit difference holds; 70 s is past
        // a whole turn of the sequence numbers.
        for packets in [40_000u64, 70_000] {
            let mut r = receiver();
            push_run(&mut r, 10, 0, 5, &[]);
            push_run(
                &mut r,
                15u16.wrapping_add(packets as u16),
                5 + packets,
                5,
                &[],
            );
            let counts = r.counts();
            assert_eq!((counts.lost, counts.restarts()), (packets, 0), "{packets}");
        }
    }

    #[test]
    fn the_sequence_wraps_with_and_without_loss() {
        let mut r = receiver();
        push_run(&mut r, 65_530, 0, 12, &[]);
        assert_eq!((r.counts().lost, r.counts().restarts()), (0, 0));
        let mut r = receiver();
        push_run(&mut r, 65_530, 0, 12, &[5, 6, 7]);
        assert_eq!((r.counts().lost, r.counts().restarts()), (3, 0));
    }

    #[test]
    fn stragglers_and_duplicates_from_before_a_restart_are_the_old_stream() {
        let mut r = receiver();
        let mut reader = r.reader();
        // The old stream, with three packets late.
        push_run(&mut r, 100, 0, 10, &[5, 6, 7]);
        assert_eq!(r.counts().lost, 3);
        // It restarts with new numbers, 20 packets on.
        push_run(&mut r, 30_000, 30, 5, &[]);
        // Three stragglers and two duplicates from before it.
        push_run(&mut r, 105, 5, 3, &[]);
        push_run(&mut r, 100, 0, 2, &[]);
        // And the new stream goes on.
        push_run(&mut r, 30_005, 35, 5, &[]);
        let counts = r.counts();
        assert_eq!(counts.restarts(), 1, "{counts:?}");
        assert_eq!(counts.old_stream, 5);
        assert_eq!(
            (counts.lost, counts.duplicates, counts.reordered),
            (3, 0, 0)
        );
        assert_eq!(reader.restarts().0, 1, "told to the ring once");
    }

    #[test]
    fn a_packet_stored_behind_what_has_been_played_is_late() {
        let mut r = receiver();
        let reader = r.reader();
        let packets = in_order(1, 1000, 6);
        push_all(&mut r, &packets[..2]);
        // Played up to frame 1000 + 3 * 48 + 10: packet 2 is wholly late,
        // packet 3 partly, the rest in time.
        reader.mark_played(1000 + 3 * 48 + 10);
        push_all(&mut r, &[packets[3], packets[2], packets[4], packets[5]]);
        let counts = r.counts();
        assert_eq!((counts.late, counts.late_frames), (2, 48 + 10));
        assert_eq!((counts.lost, counts.reordered), (0, 1));
        // A duplicate of audio already played is not late.
        push_all(&mut r, &[packets[0]]);
        assert_eq!(r.counts().late, 2);
    }

    /// A ring read by a playout, into which a packet arrives while the
    /// playout is reading it: after the frames it needs were read, before
    /// its block is done (a render takes about 0.6 ms in a debug build).
    struct ArrivesDuringRead<'a> {
        reader: crate::ring::RingReader,
        receiver: &'a mut Receiver,
        arriving: Option<(u16, u32)>,
    }

    impl crate::playout::FrameSource for ArrivesDuringRead<'_> {
        fn read_frames(&mut self, position: u32, out: &mut [f32]) {
            self.reader.read(position, out);
        }

        fn read_frames_marked(
            &mut self,
            position: u32,
            out: &mut [f32],
            marks: &mut [crate::delivery::FrameState],
        ) {
            self.reader.read_marked(position, out, marks);
            if let Some(arriving) = self.arriving.take() {
                push_all(self.receiver, &[arriving]);
            }
        }

        fn played_to(&mut self, end: u32) {
            self.reader.mark_played(end);
        }

        fn arrivals(&mut self, position: u32, frames: u32) -> Option<(u32, u32)> {
            Some(self.reader.arrivals(position, frames))
        }

        fn arrived_late_frames(&mut self) -> u64 {
            self.reader.arrived_late_frames()
        }
    }

    /// The CI case of the bench's clean direction: a packet stored while
    /// the block that needed it was being rendered played as silence and
    /// was not counted as having come after its time.
    #[test]
    fn a_packet_stored_while_its_block_is_rendered_is_counted_late() {
        let mut r = receiver();
        let reader = r.reader();
        let packets = in_order(1, 1000, 6);
        // Frames 1000 to 1192 held; the block reads 1000 to 1240.
        push_all(&mut r, &packets[..4]);
        let mut playout = crate::playout::Playout::new(CHANNELS, 48_000, 48_000);
        let mut out = vec![0f32; 240 * CHANNELS];
        let mut source = ArrivesDuringRead {
            reader,
            receiver: &mut r,
            arriving: Some(packets[4]),
        };
        playout.render(&mut source, (1000, 0.0), &mut out);
        // Frames 1192 to 1239 were played as silence, then stored.
        assert_eq!((r.counts().late, r.counts().late_frames), (1, 48));
    }

    #[test]
    fn measures_jitter_and_transit() {
        let all = packets(1000, 40);
        let mut r = receiver();
        for (i, p) in all.iter().enumerate() {
            // Alternate packets arrive 0.5 ms late.
            let late = if i % 2 == 1 { 500_000 } else { 0 };
            let arrival_frames = 1000 + (i * FRAMES) as u32 + 96 + (late / 20_833) as u32;
            r.push(p, i as i64 * 1_000_000 + late, Some(arrival_frames))
                .unwrap();
        }
        let stats = r.stats();
        assert!(
            (stats.jitter_ns - 500_000.0).abs() < 60_000.0,
            "jitter {}",
            stats.jitter_ns
        );
        assert_eq!(r.take_transit(), Some((96, 120)));
        assert_eq!(r.take_transit(), None);
    }

    /// The receiver's TS-DF, from synthetic arrivals: as EBU Tech 3337
    /// clause 3.1 computes it, a second at a time.
    #[test]
    fn measures_ts_df_a_second_at_a_time() {
        // 1 ms packets of 48 frames: 1,000 a second.
        let all = packets(1000, 3001);
        let mut r = receiver();
        for (i, p) in all.iter().enumerate() {
            // In the first second packet 10 is 700 µs late and packet 20
            // 100 µs early; the second has none; in the third one is 250 µs
            // late.
            let off = match i {
                10 => 700_000,
                20 => -100_000,
                2500 => 250_000,
                _ => 0,
            };
            r.push(p, i as i64 * 1_000_000 + off, None).unwrap();
            if i == 999 {
                let counts = r.counts();
                assert_eq!((counts.ts_df_periods, counts.ts_df_ns), (0, 0));
            }
        }
        let counts = r.counts();
        assert_eq!(counts.ts_df_periods, 3, "{counts:?}");
        assert_eq!(counts.ts_df_ns, 250_000, "{counts:?}");
        assert_eq!(counts.ts_df_worst_ns, 800_000, "{counts:?}");
        // Read the same through the lock-free reader.
        assert_eq!(r.counts_reader().read(), counts);
    }

    /// A sleep drops the second in progress: its gap is not delay.
    #[test]
    fn a_sleep_is_not_counted_as_delay_variation() {
        let all = packets(1000, 2501);
        let mut r = receiver();
        for (i, p) in all.iter().enumerate() {
            // Packets 500 to 799 never come: the machine slept. The rest
            // arrive 100 ms behind their timestamps' spacing, which without
            // the sleep told would be a second's TS-DF of 100 ms.
            if (500..800).contains(&i) {
                continue;
            }
            if i == 800 {
                r.note_sleep(890_000_000);
            }
            let late = if i >= 800 { 100_000_000 } else { 0 };
            r.push(p, i as i64 * 1_000_000 + late, None).unwrap();
        }
        let counts = r.counts();
        // The second from packet 800 on, whole: no variation.
        assert_eq!(
            (counts.ts_df_periods, counts.ts_df_worst_ns),
            (1, 0),
            "{counts:?}"
        );
    }

    #[test]
    fn a_transit_beyond_10_s_is_not_a_transit() {
        let all = packets(1000, 6);
        let mut r = receiver();
        // Re-anchoring: the arrival clock is minutes off the stream's.
        for (i, p) in all.iter().take(2).enumerate() {
            let off = 1000 + (i * FRAMES) as u32;
            r.push(p, i as i64 * 1_000_000, Some(off.wrapping_add(8_000_000)))
                .unwrap();
        }
        assert_eq!(r.take_transit(), None);
        // Then a second with sane ones and one wild one: only the sane count.
        for (i, p) in all.iter().enumerate().skip(2) {
            let off = 1000 + (i * FRAMES) as u32;
            let wild = if i == 3 { 8_000_000 } else { 96 };
            r.push(p, i as i64 * 1_000_000, Some(off.wrapping_add(wild)))
                .unwrap();
        }
        assert_eq!(r.take_transit(), Some((96, 96)));
    }
}
