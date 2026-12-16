// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One RTP stream put back together from copies that came over two or more
//! network paths ("legs"), packet by packet, as SMPTE ST 2022-7:2019
//! describes. Plain state, no I/O and no clock: the caller passes each
//! packet with the leg it came on and its arrival time.
//!
//! The merger sits in front of [`crate::receiver::Receiver::push`]. It
//! does not reorder or delay anything. Each packet is judged as it comes:
//!
//! * the first copy of a packet goes on ([`Offer::First`]); the receiver
//!   stores audio by timestamp, so a copy that repairs a loss on the faster
//!   leg lands in its own place although it comes behind later packets;
//! * a later copy of the same packet stops here ([`Offer::Copy`]), so the
//!   receiver sees each packet once, as from one clean leg;
//! * a packet further behind the stream than the receiver class's bound on
//!   the difference between the paths stops here and is counted
//!   ([`Offer::Stale`]): the merger only lets through what the class
//!   allows for, and a packet that late is no use to a playout set up for
//!   that class;
//! * a leg whose packets do not belong to the stream the first leg (the
//!   primary) carries is held back while the primary is heard
//!   ([`Offer::HeldBack`]): legs that disagree degrade to the primary
//!   alone, counted, rather than splice two streams together;
//! * what the receiver could not use anyway (not RTP, another payload
//!   type, not whole frames) goes on untouched ([`Offer::Pass`]), for the
//!   receiver to count as it does today.
//!
//! A packet is known by its SSRC, sequence number and timestamp, compared
//! in full, in a table of fixed size indexed by sequence number. The table
//! spans at least twice the class's bound in packets, at least 1,024
//! slots, so the copies of one packet always meet in it. Memory is fixed
//! at construction; [`Merger::offer`] allocates nothing.
//!
//! What a single-leg receiver does with a sender that restarts (new SSRC,
//! sequence or timestamps) is kept: the restart comes out as the first
//! packet of the new stream, once, and the receiver sees it as it would on
//! one leg. Two cases differ from one leg, both bounded by the class:
//! a packet the primary reorders by more than the bound is dropped as
//! stale (one leg would store it), and a straggler of the stream as it was
//! before a restart is dropped (one leg would store it, where its audio no
//! longer plays).
//!
//! Standard references are by clause only: ST 2022-7:2019 clause 6 (the
//! copies are identical in RTP header and payload), clause 7 and its
//! Table 1 (receiver classes and the bound on the path differential each
//! must tolerate), Annex A (matching copies by sequence number and
//! timestamp) and Annex B (counts per leg).

// Built and tested on its own in this stage. The receive session takes it
// into its packet loop when it gains a second leg (Stage 4 of the ST 2022-7
// work); until then nothing outside the tests calls it.
#![cfg_attr(not(test), allow(dead_code))]

use paradiso_proto::rtp::RtpPacket;

/// The most legs one merger takes.
pub(crate) const MAX_LEGS: usize = 4;

/// A leg not heard for this long (or 20 packet times, if longer) is
/// silent: it no longer counts as protecting the stream.
pub(crate) const LEG_SILENT_NS: i64 = 50_000_000;

/// A leg held back for this long with nothing agreeing in between is
/// taken to disagree with the primary (see [`LegState::Disagrees`]).
pub(crate) const DISAGREE_AFTER_NS: i64 = 1_000_000_000;

/// Fewest and most slots in the table of packets seen.
const MIN_SLOTS: usize = 1024;
const MAX_SLOTS: usize = 32768;

/// The receiver classes of ST 2022-7:2019 clause 7, by the largest
/// difference between the paths' delays each must ride through. Class D
/// (150 µs) is met by any of these; it is not offered by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ReceiverClass {
    /// Low skew: 10 ms. The default.
    #[default]
    A,
    /// Moderate skew: 50 ms.
    B,
    /// High skew: 450 ms, or 150 ms for a stream of 270 Mbit/s or more.
    C,
}

impl ReceiverClass {
    /// The bound on the path differential, in nanoseconds. `hbr`: whether
    /// the stream carries 270 Mbit/s or more of payload (only Class C
    /// differs).
    pub(crate) fn pd_bound_ns(self, hbr: bool) -> i64 {
        match self {
            ReceiverClass::A => 10_000_000,
            ReceiverClass::B => 50_000_000,
            ReceiverClass::C if hbr => 150_000_000,
            ReceiverClass::C => 450_000_000,
        }
    }
}

/// What a merger needs to know of the stream.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeConfig {
    /// Legs, 1 to [`MAX_LEGS`]. Leg 0 is the primary.
    pub(crate) legs: usize,
    pub(crate) class: ReceiverClass,
    /// The stream carries 270 Mbit/s or more (see [`ReceiverClass::C`]).
    pub(crate) hbr: bool,
    pub(crate) sample_rate: u32,
    pub(crate) payload_type: u8,
    /// Bytes of one frame: bytes per sample times channels.
    pub(crate) frame_bytes: usize,
    /// Frames in a packet, as described: sizes the table.
    pub(crate) packet_frames: u32,
}

/// What became of a packet offered to the merger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offer {
    /// The first copy: hand it to the receiver.
    First,
    /// A copy of a packet already handed on (or held back): drop it.
    Copy,
    /// Behind the stream by more than the class allows, or a straggler of
    /// the stream as it was before a restart: drop it.
    Stale,
    /// From a leg that disagrees with the primary while the primary is
    /// heard: drop it.
    HeldBack,
    /// Not a packet the receiver can use: hand it on unchanged, for the
    /// receiver to count as rejected as it would from one leg.
    Pass,
}

/// How a leg is doing, as of a given time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegState {
    /// Never heard.
    Absent,
    /// Heard within [`LEG_SILENT_NS`], and agreeing with the stream.
    Active,
    /// Heard once, but not within [`LEG_SILENT_NS`].
    Silent,
    /// Its packets disagree with the primary's (another SSRC, another
    /// sequence or timestamp base, or other bytes under the same header):
    /// held back while the primary is heard.
    Disagrees,
}

/// What came on one leg. Its own loss, reordering and restarts are counted
/// from its own packets alone, as [`crate::receiver::ReceiveCounts`] counts
/// them for a single stream.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LegCounts {
    /// Packets taken on the leg (not those passed on as unusable).
    pub(crate) packets: u64,
    /// Packets this leg delivered first, so handed on.
    pub(crate) first: u64,
    /// Copies that came after another's, so dropped.
    pub(crate) copies: u64,
    pub(crate) lost: u64,
    pub(crate) reordered: u64,
    /// The leg's own repeats of a packet among the last it remembers.
    pub(crate) duplicates: u64,
    pub(crate) ssrc_changes: u64,
    pub(crate) sequence_restarts: u64,
    pub(crate) timestamp_jumps: u64,
    /// Packets of the leg's stream as it was before its last restart.
    pub(crate) old_stream: u64,
    /// Packets only this leg delivered: the other legs' losses it
    /// repaired. Booked when the packet leaves the table, or at
    /// [`Merger::settle`].
    pub(crate) only_here: u64,
    /// Packets dropped as [`Offer::Stale`].
    pub(crate) outside_window: u64,
    /// Packets dropped as [`Offer::HeldBack`].
    pub(crate) held_back: u64,
    /// Held back for another SSRC than the stream's.
    pub(crate) ssrc_differs: u64,
    /// Held back for the same SSRC with a sequence and timestamp that do
    /// not continue the stream (another timestamp or sequence base).
    pub(crate) timestamp_differs: u64,
    /// Copies whose bytes (header extension, payload or its length)
    /// differ from the first copy's under the same SSRC, sequence and
    /// timestamp. The first copy is kept.
    pub(crate) payload_differs: u64,
    /// Times the leg was found to disagree (see [`LegState::Disagrees`]).
    pub(crate) disagreements: u64,
    /// Packets passed on as [`Offer::Pass`].
    pub(crate) unusable: u64,
    /// The leg's arrival jitter, as RFC 3550 defines it, in nanoseconds.
    pub(crate) jitter_ns: f64,
}

/// What came out of the merger, all legs together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MergeCounts {
    /// Packets handed on as [`Offer::First`].
    pub(crate) first: u64,
    pub(crate) copies: u64,
    pub(crate) stale: u64,
    pub(crate) held_back: u64,
    pub(crate) passed: u64,
    /// Packets skipped by every leg: what will play as silence.
    pub(crate) lost: u64,
    /// Packets handed on behind a later one: a leg's reordering, or a
    /// repair by a slower leg.
    pub(crate) reordered: u64,
    /// Times the stream handed on restarted (new SSRC, sequence or
    /// timestamps), as the receiver will see them.
    pub(crate) restarts: u64,
}

/// A packet's identity and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Head {
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
    frames: u32,
}

/// How many packets on from `from` a packet is, if its timestamp moved by
/// the same number of packets of `frames` as its sequence number did
/// (modulo 2^16): as `receiver::continues`.
fn steps(from: Head, to: Head, frames: u32) -> Option<i64> {
    let moved = to.timestamp.wrapping_sub(from.timestamp) as i32 as i64;
    let frames = frames as i64;
    if frames == 0 || moved % frames != 0 {
        return None;
    }
    let packets = moved / frames;
    (packets.rem_euclid(1 << 16) == to.sequence.wrapping_sub(from.sequence) as i64)
        .then_some(packets)
}

fn continues(from: Head, to: Head) -> Option<i64> {
    if from.ssrc != to.ssrc {
        return None;
    }
    steps(from, to, from.frames).or_else(|| steps(from, to, to.frames))
}

/// Frames `to` lies behind `from`.
fn behind(from: Head, to: Head) -> i64 {
    from.timestamp.wrapping_sub(to.timestamp) as i32 as i64
}

/// Where a packet stands against a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rel {
    /// Nothing seen yet.
    Start,
    /// Continues it, this many packets on (> 0).
    Ahead(i64),
    /// Continues it, this many packets back (<= 0).
    Behind(i64),
    /// Continues the stream as it was before the last restart.
    Old(i64),
    /// Does not continue it: a restart, or another stream.
    Disc,
}

/// Epochs run 0..=0xFFFE; a slot marked with 0xFFFF is empty.
const UNSEEN: u32 = u32::MAX;

/// A stream's newest packet and which sequence numbers came, as the
/// receiver's own tracker keeps them; clearing is O(1) (by epoch), so a
/// run of restarts costs no more than a run of packets.
struct Track {
    newest: Option<Head>,
    old: Option<Head>,
    seen: Box<[u32]>,
    epoch: u16,
    lost: u64,
    reordered: u64,
    duplicates: u64,
    ssrc_changes: u64,
    sequence_restarts: u64,
    timestamp_jumps: u64,
    old_stream: u64,
}

impl Track {
    fn new(slots: usize) -> Self {
        Track {
            newest: None,
            old: None,
            seen: vec![UNSEEN; slots].into_boxed_slice(),
            epoch: 0,
            lost: 0,
            reordered: 0,
            duplicates: 0,
            ssrc_changes: 0,
            sequence_restarts: 0,
            timestamp_jumps: 0,
            old_stream: 0,
        }
    }

    fn mark(&self, sequence: u16) -> u32 {
        (self.epoch as u32) << 16 | sequence as u32
    }

    fn index(&self, sequence: u16) -> usize {
        sequence as usize & (self.seen.len() - 1)
    }

    fn forget(&mut self) {
        self.epoch += 1;
        if self.epoch == u16::MAX {
            self.epoch = 0;
            self.seen.fill(UNSEEN);
        }
    }

    fn relate(&self, h: Head) -> Rel {
        let Some(newest) = self.newest else {
            return Rel::Start;
        };
        if let Some(k) = continues(newest, h) {
            return if k > 0 { Rel::Ahead(k) } else { Rel::Behind(k) };
        }
        match self.old.and_then(|old| continues(old, h)) {
            Some(k) => Rel::Old(k),
            None => Rel::Disc,
        }
    }

    fn take(&mut self, rel: Rel, h: Head) {
        let slots = self.seen.len() as i64;
        match rel {
            Rel::Start => {
                self.forget();
                self.newest = Some(h);
            }
            Rel::Ahead(k) => {
                let from = self.newest.map_or(h.sequence, |n| n.sequence);
                for skipped in 1..k.min(slots) {
                    let at = self.index(from.wrapping_add(skipped as u16));
                    self.seen[at] = UNSEEN;
                }
                self.lost += (k - 1) as u64;
                self.newest = Some(h);
            }
            Rel::Behind(k) => {
                let at = self.index(h.sequence);
                if -k < slots && self.seen[at] == self.mark(h.sequence) {
                    self.duplicates += 1;
                    return;
                }
                self.lost = self.lost.saturating_sub(1);
                self.reordered += 1;
                if -k >= slots {
                    return;
                }
            }
            Rel::Old(_) => {
                self.old_stream += 1;
                return;
            }
            Rel::Disc => {
                let newest = self.newest.unwrap_or(h);
                if newest.ssrc != h.ssrc {
                    self.ssrc_changes += 1;
                } else if h.sequence == newest.sequence.wrapping_add(1) {
                    self.timestamp_jumps += 1;
                } else {
                    self.sequence_restarts += 1;
                }
                self.forget();
                self.old = Some(newest);
                self.newest = Some(h);
            }
        }
        let at = self.index(h.sequence);
        self.seen[at] = self.mark(h.sequence);
    }
}

const EMPTY: u8 = u8::MAX;
/// The entry's packet was handed on (not only held back).
const EMITTED: u8 = 1;
/// Its `only_here` has been booked.
const SETTLED: u8 = 2;

/// One packet remembered: 24 bytes.
#[derive(Debug, Clone, Copy)]
struct Entry {
    hash: u64,
    ssrc: u32,
    timestamp: u32,
    sequence: u16,
    /// Legs that delivered it, one bit each.
    seen_by: u8,
    flags: u8,
    /// The leg whose copy was handed on or held back; [`EMPTY`] if none.
    first_by: u8,
}

impl Entry {
    const EMPTY: Entry = Entry {
        hash: 0,
        ssrc: 0,
        timestamp: 0,
        sequence: 0,
        seen_by: 0,
        flags: 0,
        first_by: EMPTY,
    };

    fn holds(&self, h: Head) -> bool {
        self.first_by != EMPTY
            && self.ssrc == h.ssrc
            && self.sequence == h.sequence
            && self.timestamp == h.timestamp
    }
}

/// A 64-bit digest of a whole datagram, to tell copies whose bytes
/// differ. Each step is one-to-one in both the running value and the next
/// word, so two datagrams of one length that differ in a single 8-byte
/// word never collide. Not proof against a crafted collision, which could
/// only hide a difference from the counts.
fn digest(bytes: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = 0xCBF2_9CE4_8422_2325 ^ bytes.len() as u64;
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        h = (h ^ u64::from_le_bytes(*word))
            .wrapping_mul(K)
            .rotate_left(29);
    }
    let mut w = 0u64;
    for (i, b) in rest.iter().enumerate() {
        w |= (*b as u64) << (8 * i);
    }
    h = (h ^ w).wrapping_mul(K);
    h ^ (h >> 32)
}

struct Leg {
    track: Track,
    counts: LegCounts,
    /// Last packet taken, at all.
    heard: Option<i64>,
    /// Last packet that belonged to the stream being handed on.
    followed: Option<i64>,
    last_arrival: Option<(i64, u32)>,
    /// Held back, with nothing agreeing since this time.
    differs_since: Option<i64>,
    /// Counted in `disagreements` for the current run of being held back.
    told: bool,
    /// A copy of this leg's carried other bytes than the primary's: its
    /// packets are held back while a lower leg is heard, until a copy
    /// agrees again.
    bytes_differ: bool,
}

impl Leg {
    fn new(slots: usize) -> Self {
        Leg {
            track: Track::new(slots),
            counts: LegCounts::default(),
            heard: None,
            followed: None,
            last_arrival: None,
            differs_since: None,
            told: false,
            bytes_differ: false,
        }
    }

    fn agrees(&mut self, now: i64) {
        self.followed = Some(now);
        self.differs_since = None;
        self.told = false;
    }
}

/// Merges the legs of one stream (see the [module](self) documentation).
pub(crate) struct Merger {
    config: MergeConfig,
    /// The class's bound, in frames.
    bound_frames: i64,
    silent_ns: i64,
    table: Box<[Entry]>,
    /// The stream handed on.
    merged: Track,
    legs: Box<[Leg]>,
    counts: MergeCounts,
}

impl Merger {
    /// A merger for `config.legs` legs. Panics if that is 0 or more than
    /// [`MAX_LEGS`], or if the frame size, packet size or rate is 0.
    pub(crate) fn new(config: MergeConfig) -> Self {
        assert!(
            (1..=MAX_LEGS).contains(&config.legs),
            "1 to {MAX_LEGS} legs, not {}",
            config.legs
        );
        assert!(config.frame_bytes > 0 && config.packet_frames > 0 && config.sample_rate > 0);
        let bound_ns = config.class.pd_bound_ns(config.hbr) as u128;
        let rate = config.sample_rate as u128;
        let bound_frames = (bound_ns * rate).div_ceil(1_000_000_000) as i64;
        let packet_ns = config.packet_frames as i64 * 1_000_000_000 / config.sample_rate as i64;
        let slots = slots(bound_frames, config.packet_frames);
        Merger {
            config,
            bound_frames,
            silent_ns: LEG_SILENT_NS.max(20 * packet_ns),
            table: vec![Entry::EMPTY; slots].into_boxed_slice(),
            merged: Track::new(slots),
            legs: (0..config.legs).map(|_| Leg::new(slots)).collect(),
            counts: MergeCounts::default(),
        }
    }

    /// Packets the table remembers.
    pub(crate) fn window_packets(&self) -> usize {
        self.table.len()
    }

    /// The class's bound on the path differential, in frames.
    pub(crate) fn bound_frames(&self) -> i64 {
        self.bound_frames
    }

    /// Bytes this merger holds, all of it allocated by [`Merger::new`].
    pub(crate) fn memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(&*self.table)
            + std::mem::size_of_val(&*self.merged.seen)
            + self
                .legs
                .iter()
                .map(|l| std::mem::size_of::<Leg>() + std::mem::size_of_val(&*l.track.seen))
                .sum::<usize>()
    }

    /// What came out, all legs together.
    pub(crate) fn counts(&self) -> MergeCounts {
        let mut counts = self.counts;
        counts.lost = self.merged.lost;
        counts.reordered = self.merged.reordered;
        counts.restarts =
            self.merged.ssrc_changes + self.merged.sequence_restarts + self.merged.timestamp_jumps;
        counts
    }

    /// What came on leg `leg`.
    pub(crate) fn leg_counts(&self, leg: usize) -> LegCounts {
        let l = &self.legs[leg];
        let t = &l.track;
        LegCounts {
            lost: t.lost,
            reordered: t.reordered,
            duplicates: t.duplicates,
            ssrc_changes: t.ssrc_changes,
            sequence_restarts: t.sequence_restarts,
            timestamp_jumps: t.timestamp_jumps,
            old_stream: t.old_stream,
            ..l.counts
        }
    }

    /// How leg `leg` is doing at local time `now_ns`.
    pub(crate) fn leg_state(&self, leg: usize, now_ns: i64) -> LegState {
        let l = &self.legs[leg];
        match l.heard {
            None => LegState::Absent,
            Some(at) if now_ns.saturating_sub(at) > self.silent_ns => LegState::Silent,
            Some(_) if l.bytes_differ || l.told => LegState::Disagrees,
            Some(_) => LegState::Active,
        }
    }

    /// Whether two or more legs are [`LegState::Active`] at `now_ns`: a
    /// loss on any one of them would be repaired.
    pub(crate) fn protected(&self, now_ns: i64) -> bool {
        (0..self.legs.len())
            .filter(|&leg| self.leg_state(leg, now_ns) == LegState::Active)
            .count()
            >= 2
    }

    /// Books `only_here` for every packet in the table now, rather than
    /// when each leaves it, for counts that are whole at a session's end.
    pub(crate) fn settle(&mut self) {
        for slot in 0..self.table.len() {
            self.settle_slot(slot);
        }
    }

    /// Judges `packet`, which came on leg `leg` at local time `arrival_ns`
    /// (the clock is the caller's; only differences between arrivals are
    /// used). Panics if `leg` is not one of the merger's legs.
    pub(crate) fn offer(&mut self, leg: usize, packet: &[u8], arrival_ns: i64) -> Offer {
        assert!(leg < self.legs.len(), "leg {leg} of {}", self.legs.len());
        let Some(h) = self.usable(packet) else {
            self.legs[leg].counts.unusable += 1;
            self.counts.passed += 1;
            return Offer::Pass;
        };
        let digest = digest(packet);
        self.heard(leg, h, arrival_ns);

        let slot = h.sequence as usize & (self.table.len() - 1);
        let entry = self.table[slot];
        if entry.holds(h) {
            if entry.flags & EMITTED != 0 || entry.first_by as usize == leg {
                return self.copy(leg, slot, digest, arrival_ns);
            }
            // Held back from a leg whose bytes differed: compare, then
            // judge this copy as new.
            let holder = entry.first_by as usize;
            if entry.hash == digest {
                self.legs[holder].bytes_differ = false;
                self.legs[holder].agrees(arrival_ns);
            } else {
                self.legs[leg].counts.payload_differs += 1;
            }
        }

        let bound = self.bound_frames;
        let slots = self.table.len() as i64;
        match self.merged.relate(h) {
            rel @ (Rel::Start | Rel::Ahead(_)) => {
                self.forward(leg, slot, h, rel, digest, arrival_ns)
            }
            Rel::Behind(k) => {
                let newest = self.merged.newest.unwrap_or(h);
                if -k >= slots || behind(newest, h) > bound {
                    self.stale(leg, arrival_ns)
                } else {
                    self.forward(leg, slot, h, Rel::Behind(k), digest, arrival_ns)
                }
            }
            // A straggler of the stream before a restart: its audio is no
            // longer played, and its slot may hold the new stream's.
            Rel::Old(k) if k <= 0 => self.stale(leg, arrival_ns),
            Rel::Old(_) | Rel::Disc => self.discontinuity(leg, slot, h, digest, arrival_ns),
        }
    }

    /// The packet's identity, if the receiver could use it.
    fn usable(&self, packet: &[u8]) -> Option<Head> {
        let p = RtpPacket::parse(packet).ok()?;
        let frame_bytes = self.config.frame_bytes;
        let frames = p.payload.len() / frame_bytes;
        if p.header.payload_type != self.config.payload_type
            || frames == 0
            || p.payload.len() % frame_bytes != 0
            || frames > u32::MAX as usize
        {
            return None;
        }
        Some(Head {
            ssrc: p.header.ssrc,
            sequence: p.header.sequence,
            timestamp: p.header.timestamp,
            frames: frames as u32,
        })
    }

    /// The leg's own accounting of a usable packet.
    fn heard(&mut self, leg: usize, h: Head, now: i64) {
        let rate = self.config.sample_rate as f64;
        let l = &mut self.legs[leg];
        l.counts.packets += 1;
        l.heard = Some(now);
        if let Some((last_ns, last_timestamp)) = l.last_arrival {
            let sent_apart = h.timestamp.wrapping_sub(last_timestamp) as i32 as f64 * 1e9 / rate;
            let deviation = (now.saturating_sub(last_ns) as f64 - sent_apart).abs();
            l.counts.jitter_ns += (deviation - l.counts.jitter_ns) / 16.0;
        }
        l.last_arrival = Some((now, h.timestamp));
        let rel = l.track.relate(h);
        l.track.take(rel, h);
    }

    /// Whether a leg below `leg` is following the stream handed on: then
    /// `leg` may not lead it elsewhere.
    fn lower_heard(&self, leg: usize, now: i64) -> bool {
        self.legs[..leg].iter().any(|l| {
            l.followed
                .is_some_and(|at| now.saturating_sub(at) <= self.silent_ns)
        })
    }

    fn copy(&mut self, leg: usize, slot: usize, digest: u64, now: i64) -> Offer {
        let entry = &mut self.table[slot];
        entry.seen_by |= 1 << leg;
        let first = entry.first_by as usize;
        let same = entry.hash == digest;
        self.legs[leg].counts.copies += 1;
        self.counts.copies += 1;
        if !same {
            self.legs[leg].counts.payload_differs += 1;
            // The primary's bytes win: the higher of the two legs is the
            // one that disagrees.
            let suspect = leg.max(first);
            if suspect != leg.min(first) {
                self.bytes_differ(suspect, now);
            }
        } else if first != leg {
            for l in [leg, first] {
                self.legs[l].bytes_differ = false;
                self.legs[l].agrees(now);
            }
        }
        Offer::Copy
    }

    fn bytes_differ(&mut self, leg: usize, now: i64) {
        let l = &mut self.legs[leg];
        if !l.bytes_differ {
            l.bytes_differ = true;
            l.counts.disagreements += 1;
        }
        l.differs_since.get_or_insert(now);
    }

    fn stale(&mut self, leg: usize, now: i64) -> Offer {
        let l = &mut self.legs[leg];
        l.counts.outside_window += 1;
        // It follows the stream, late: it still holds the stream to its
        // primary, so a lower leg that lags cannot be overruled.
        l.followed = Some(now);
        self.counts.stale += 1;
        Offer::Stale
    }

    fn held_back(&mut self, leg: usize) -> Offer {
        self.legs[leg].counts.held_back += 1;
        self.counts.held_back += 1;
        Offer::HeldBack
    }

    fn forward(
        &mut self,
        leg: usize,
        slot: usize,
        h: Head,
        rel: Rel,
        digest: u64,
        now: i64,
    ) -> Offer {
        let carried = {
            let e = self.table[slot];
            if e.holds(h) {
                e.seen_by
            } else {
                0
            }
        };
        if self.legs[leg].bytes_differ && self.lower_heard(leg, now) {
            // Kept, not handed on, so that the lower leg's copy is
            // compared with it and still handed on.
            self.replace(slot, h, digest, leg, carried, 0);
            self.legs[leg].followed = Some(now);
            return self.held_back(leg);
        }
        self.replace(slot, h, digest, leg, carried, EMITTED);
        self.merged.take(rel, h);
        let l = &mut self.legs[leg];
        if !l.bytes_differ {
            l.agrees(now);
        } else {
            l.followed = Some(now);
        }
        l.counts.first += 1;
        self.counts.first += 1;
        Offer::First
    }

    /// A packet that does not continue the stream handed on: a restart if
    /// no lower leg is following that stream, else held back.
    fn discontinuity(&mut self, leg: usize, slot: usize, h: Head, digest: u64, now: i64) -> Offer {
        if !self.lower_heard(leg, now) {
            return self.forward(leg, slot, h, Rel::Disc, digest, now);
        }
        let other_ssrc = self.merged.newest.is_some_and(|n| n.ssrc != h.ssrc);
        let l = &mut self.legs[leg];
        if other_ssrc {
            l.counts.ssrc_differs += 1;
        } else {
            l.counts.timestamp_differs += 1;
        }
        let since = *l.differs_since.get_or_insert(now);
        if !l.told && now.saturating_sub(since) >= DISAGREE_AFTER_NS {
            l.told = true;
            l.counts.disagreements += 1;
        }
        self.held_back(leg)
    }

    fn replace(&mut self, slot: usize, h: Head, digest: u64, leg: usize, carried: u8, flags: u8) {
        if !self.table[slot].holds(h) {
            self.settle_slot(slot);
        }
        self.table[slot] = Entry {
            hash: digest,
            ssrc: h.ssrc,
            timestamp: h.timestamp,
            sequence: h.sequence,
            seen_by: carried | 1 << leg,
            flags,
            first_by: leg as u8,
        };
    }

    fn settle_slot(&mut self, slot: usize) {
        let e = &mut self.table[slot];
        if e.first_by == EMPTY || e.flags & EMITTED == 0 || e.flags & SETTLED != 0 {
            return;
        }
        e.flags |= SETTLED;
        if e.seen_by.count_ones() == 1 {
            self.legs[e.first_by as usize].counts.only_here += 1;
        }
    }

    #[cfg(test)]
    fn newest(&self) -> (Option<Head>, Option<Head>) {
        (self.merged.newest, self.merged.old)
    }
}

/// Table slots for a bound of `bound_frames` and packets of
/// `packet_frames`: twice the bound in packets and one more, as a power of
/// two (so the sequence number's wrap at 2^16 keeps slots in step), within
/// [`MIN_SLOTS`]..=[`MAX_SLOTS`].
fn slots(bound_frames: i64, packet_frames: u32) -> usize {
    let packets = (bound_frames as u64).div_ceil(packet_frames as u64) as usize;
    (2 * packets + 1)
        .next_power_of_two()
        .clamp(MIN_SLOTS, MAX_SLOTS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::{Receiver, ReceiverConfig};
    use crate::send_session::tests::counting::{COUNTING, EVENTS};
    use crate::sender::Packetizer;
    use paradiso_proto::pcm::Encoding;
    use paradiso_proto::rtp::{RtpHeader, HEADER_LEN};
    use std::cell::Cell;
    use std::collections::HashMap;

    const RATE: u32 = 48_000;
    const PT: u8 = 96;
    const CH: usize = 2;
    const FRAME_BYTES: usize = 3 * CH;
    const MS: i64 = 1_000_000;

    fn config(class: ReceiverClass, hbr: bool, frames: u32) -> MergeConfig {
        MergeConfig {
            legs: 2,
            class,
            hbr,
            sample_rate: RATE,
            payload_type: PT,
            frame_bytes: FRAME_BYTES,
            packet_frames: frames,
        }
    }

    fn packet_ns(frames: u32) -> i64 {
        frames as i64 * 1_000_000_000 / RATE as i64
    }

    /// Seeded xorshift64*, so every run sees the same cases.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    /// `n` packets of one stream, made by the sender's own packetizer,
    /// each with audio of its own.
    fn stream(
        ssrc: u32,
        first_sequence: u16,
        first_timestamp: u32,
        frames: u32,
        n: usize,
    ) -> Vec<Vec<u8>> {
        let mut packetizer = Packetizer::new(PT, Encoding::L24, CH, ssrc, first_sequence);
        let mut samples = vec![0.0f32; frames as usize * CH];
        let mut out = Vec::new();
        (0..n)
            .map(|i| {
                for (j, s) in samples.iter_mut().enumerate() {
                    *s = ((i * 31 + j * 7) % 1000) as f32 / 1000.0 - 0.5;
                }
                packetizer.packet(
                    first_timestamp.wrapping_add(i as u32 * frames),
                    &samples,
                    &mut out,
                );
                out.clone()
            })
            .collect()
    }

    /// Arrivals: packet `i` of leg `l` at `i` packet times plus the leg's
    /// delay, if `keep(l, i)`; in time order, leg 0 first at a tie.
    fn schedule(
        n: usize,
        frames: u32,
        delay: [i64; 2],
        keep: impl Fn(usize, usize) -> bool,
    ) -> Vec<(i64, usize, usize)> {
        let mut arrivals: Vec<_> = (0..2)
            .flat_map(|leg| (0..n).map(move |i| (leg, i)))
            .filter(|&(leg, i)| keep(leg, i))
            .map(|(leg, i)| (i as i64 * packet_ns(frames) + delay[leg], leg, i))
            .collect();
        arrivals.sort();
        arrivals
    }

    /// Offers every arrival; gives (leg, packet, what became of it).
    fn feed(
        m: &mut Merger,
        legs: [&[Vec<u8>]; 2],
        arrivals: &[(i64, usize, usize)],
    ) -> Vec<(usize, usize, Offer)> {
        arrivals
            .iter()
            .map(|&(at, leg, i)| (leg, i, m.offer(leg, &legs[leg][i], at)))
            .collect()
    }

    fn firsts(results: &[(usize, usize, Offer)]) -> Vec<(usize, usize)> {
        results
            .iter()
            .filter(|r| r.2 == Offer::First)
            .map(|r| (r.0, r.1))
            .collect()
    }

    fn indices(firsts: &[(usize, usize)]) -> Vec<usize> {
        firsts.iter().map(|f| f.1).collect()
    }

    #[test]
    fn window_sizes_by_class_and_packet_time() {
        // (class, hbr, frames per packet at 48 kHz, slots).
        let cases = [
            (ReceiverClass::A, false, 48, 1024),
            (ReceiverClass::A, false, 6, 1024),
            (ReceiverClass::B, false, 48, 1024),
            (ReceiverClass::B, false, 6, 1024),
            (ReceiverClass::C, true, 48, 1024),
            (ReceiverClass::C, false, 48, 1024),
            (ReceiverClass::C, true, 6, 4096),
            (ReceiverClass::C, false, 6, 8192),
        ];
        for (class, hbr, frames, slots) in cases {
            let m = Merger::new(config(class, hbr, frames));
            assert_eq!(m.window_packets(), slots, "{class:?} hbr {hbr} {frames}");
            assert_eq!(
                m.bound_frames(),
                class.pd_bound_ns(hbr) * RATE as i64 / 1_000_000_000
            );
            // Twice the bound in packets fits, so the copies of one packet
            // always meet in the table.
            assert!(slots as i64 * frames as i64 > 2 * m.bound_frames());
        }
        assert_eq!(std::mem::size_of::<Entry>(), 24);
        let a = Merger::new(config(ReceiverClass::A, false, 48));
        let c = Merger::new(config(ReceiverClass::C, false, 6));
        assert!(a.memory_bytes() < 40 * 1024, "{}", a.memory_bytes());
        assert!(c.memory_bytes() < 300 * 1024, "{}", c.memory_bytes());
    }

    #[test]
    fn the_digest_tells_any_single_word_apart() {
        let mut rng = Rng(7);
        let base: Vec<u8> = (0..300).map(|_| rng.next() as u8).collect();
        let d = digest(&base);
        for at in 0..base.len() {
            for bit in 0..8 {
                let mut other = base.clone();
                other[at] ^= 1 << bit;
                assert_ne!(digest(&other), d, "byte {at} bit {bit}");
            }
        }
        assert_ne!(digest(&base[..299]), d);
    }

    // Property 1.
    #[test]
    fn two_clean_legs_hand_on_one_legs_packets_in_order_each_once() {
        let n = 10_000;
        let packets = stream(0x1234, 100, 5000, 48, n);
        for delay in [[0, 0], [0, MS], [MS, 0], [0, 7 * MS], [3 * MS, 0]] {
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let arrivals = schedule(n, 48, delay, |_, _| true);
            let results = feed(&mut m, [&packets, &packets], &arrivals);
            let firsts = firsts(&results);
            assert_eq!(indices(&firsts), (0..n).collect::<Vec<_>>(), "{delay:?}");
            let copies = results.iter().filter(|r| r.2 == Offer::Copy).count();
            assert_eq!(copies, n, "{delay:?}");
            m.settle();
            for leg in 0..2 {
                let c = m.leg_counts(leg);
                assert_eq!(c.only_here, 0);
                assert_eq!(c.packets, n as u64);
                assert_eq!(
                    c.lost + c.outside_window + c.held_back + c.payload_differs,
                    0
                );
            }
            let merged = m.counts();
            assert_eq!((merged.first, merged.copies), (n as u64, n as u64));
            assert_eq!((merged.lost, merged.reordered, merged.restarts), (0, 0, 0));
            assert!(m.protected(arrivals.last().unwrap().0));
        }
    }

    // Property 2.
    #[test]
    fn a_loss_on_one_leg_comes_from_the_other() {
        let n = 10_000;
        let packets = stream(7, 65_000, 0, 48, n);
        let mut rng = Rng(0x5EED);
        // 10 % on each leg, independently; the first and last packets on
        // both, so that every loss lies between packets that came.
        let lost: Vec<[bool; 2]> = (0..n)
            .map(|i| {
                let edge = i == 0 || i == n - 1;
                [!edge && rng.chance(10), !edge && rng.chance(10)]
            })
            .collect();
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        let arrivals = schedule(n, 48, [0, 2 * MS], |leg, i| !lost[i][leg]);
        let results = feed(&mut m, [&packets, &packets], &arrivals);
        let mut got = indices(&firsts(&results));
        got.sort();
        let union: Vec<usize> = (0..n).filter(|&i| !(lost[i][0] && lost[i][1])).collect();
        assert_eq!(got, union, "every packet that came on either leg, once");
        m.settle();
        let only = |leg: usize| {
            (0..n)
                .filter(|&i| !lost[i][leg] && lost[i][1 - leg])
                .count() as u64
        };
        let dropped = |leg: usize| (0..n).filter(|&i| lost[i][leg]).count() as u64;
        for leg in 0..2 {
            let c = m.leg_counts(leg);
            assert_eq!(c.only_here, only(leg), "leg {leg}");
            assert_eq!(c.lost, dropped(leg), "leg {leg}");
            assert_eq!(c.outside_window, 0);
        }
        let both = (0..n).filter(|&i| lost[i][0] && lost[i][1]).count() as u64;
        assert!(both > 0);
        assert_eq!(m.counts().lost, both, "only what every leg lost is lost");
        assert_eq!(
            m.leg_counts(0).first + m.leg_counts(1).first,
            m.counts().first
        );
    }

    // Property 3.
    #[test]
    fn a_leg_late_by_up_to_the_bound_repairs_and_later_is_counted() {
        let cases = [
            (ReceiverClass::A, false, 48),
            (ReceiverClass::A, false, 6),
            (ReceiverClass::B, false, 48),
            (ReceiverClass::B, false, 6),
            (ReceiverClass::C, true, 6),
            (ReceiverClass::C, false, 48),
            (ReceiverClass::C, false, 6),
        ];
        for (class, hbr, frames) in cases {
            let p = packet_ns(frames);
            let bound = class.pd_bound_ns(hbr);
            let n = (3 * bound / p) as usize + 100;
            let packets = stream(9, 1, 0, frames, n);
            // The other leg loses every fifth packet; either leg is the
            // slow one.
            // Not near the end, where the fast leg's last packet is
            // within the bound of everything the slow leg still brings.
            let tail = n - 2 * (bound / p) as usize - 4;
            let drops = |i: usize| i % 5 == 2 && i < tail;
            for slow in [1, 0] {
                for (delay, inside) in [(bound, true), (bound + 2 * p, false)] {
                    let mut lateness = [0; 2];
                    lateness[slow] = delay;
                    let fast = 1 - slow;
                    let mut m = Merger::new(config(class, hbr, frames));
                    let arrivals = schedule(n, frames, lateness, |leg, i| leg == slow || !drops(i));
                    let results = feed(&mut m, [&packets, &packets], &arrivals);
                    let got = indices(&firsts(&results));
                    let what = format!("{class:?} hbr {hbr} {frames} slow {slow} inside {inside}");
                    let dropped = (0..n).filter(|&i| drops(i)).count() as u64;
                    if inside {
                        let mut sorted = got.clone();
                        sorted.sort();
                        assert_eq!(sorted, (0..n).collect::<Vec<_>>(), "{what}");
                        assert_eq!(m.leg_counts(slow).outside_window, 0, "{what}");
                        assert_eq!(m.counts().lost, 0, "{what}");
                    } else {
                        // Nothing behind the bound is handed on: what
                        // comes out is the fast leg's, in order.
                        let expected: Vec<usize> = (0..n).filter(|&i| !drops(i)).collect();
                        assert_eq!(got, expected, "{what}");
                        assert_eq!(m.leg_counts(slow).outside_window, dropped, "{what}");
                        assert_eq!(m.counts().lost, dropped, "{what}");
                        assert_eq!(m.leg_counts(fast).outside_window, 0, "{what}");
                    }
                }
            }
        }
    }

    // Property 4.
    #[test]
    fn no_packet_comes_out_twice_over_a_long_run_through_the_wrap() {
        const N: usize = 1 << 20;
        const FRAMES: u32 = 48;
        let p = packet_ns(FRAMES);
        let mut m = Merger::new(config(ReceiverClass::A, false, FRAMES));
        let memory = m.memory_bytes();
        let mut rng = Rng(0xD0_0D);
        let mut out = vec![0u64; N / 64];
        let mut present = vec![0u64; N / 64];
        let mut both_lost = 0u64;
        let mut repeated = 0u64;
        let mut lost = [[false; 2]; 4];
        let mut buf = [
            vec![0u8; HEADER_LEN + 48 * FRAME_BYTES],
            vec![0u8; HEADER_LEN + 48 * FRAME_BYTES],
        ];
        let make = |buf: &mut Vec<u8>, i: usize| {
            RtpHeader {
                marker: false,
                payload_type: PT,
                sequence: 65_000u16.wrapping_add(i as u16),
                timestamp: i as u32 * FRAMES,
                ssrc: 0xABCD,
            }
            .write(buf);
            for (j, b) in buf[HEADER_LEN..].iter_mut().enumerate() {
                *b = (i.wrapping_mul(2_654_435_761) >> (j % 24)) as u8 ^ j as u8;
            }
        };
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        // Leg 1 is three packets behind leg 0; each loses 1 %, and leg 0
        // sends every 997th packet twice.
        for step in 0..N + 3 {
            let at = step as i64 * p;
            if step < N {
                let i = step;
                let edge = i == 0 || i == N - 1;
                lost[i % 4] = [!edge && rng.chance(1), !edge && rng.chance(1)];
                if lost[i % 4][0] && lost[i % 4][1] {
                    both_lost += 1;
                } else {
                    present[i / 64] |= 1 << (i % 64);
                }
                if !lost[i % 4][0] {
                    make(&mut buf[0], i);
                    let times = if i % 997 == 0 { 2 } else { 1 };
                    repeated += times - 1;
                    for _ in 0..times {
                        if m.offer(0, &buf[0], at) == Offer::First {
                            assert_eq!(out[i / 64] & 1 << (i % 64), 0, "packet {i} twice");
                            out[i / 64] |= 1 << (i % 64);
                        }
                    }
                }
            }
            if step >= 3 {
                let i = step - 3;
                if !lost[i % 4][1] {
                    make(&mut buf[1], i);
                    if m.offer(1, &buf[1], at) == Offer::First {
                        assert_eq!(out[i / 64] & 1 << (i % 64), 0, "packet {i} twice");
                        out[i / 64] |= 1 << (i % 64);
                    }
                }
            }
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0, "offer allocated");
        assert_eq!(out, present, "every packet that came, once");
        assert_eq!(m.memory_bytes(), memory);
        assert_eq!(m.counts().lost, both_lost);
        assert_eq!(m.leg_counts(0).duplicates, repeated);
        assert_eq!(m.counts().restarts, 0);
    }

    // Property 5.
    #[test]
    fn a_leg_absent_at_first_then_vanishing_and_returning() {
        let n = 6000;
        let packets = stream(5, 30_000, 1_000_000, 48, n);
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        // Leg 1 (2 ms behind) is first heard at packet 1000; leg 0 is
        // gone from packet 2000 to 4999.
        let arrivals = schedule(n, 48, [0, 2 * MS], |leg, i| match leg {
            0 => !(2000..5000).contains(&i),
            _ => i >= 1000,
        });
        let mut states = Vec::new();
        let mut got = Vec::new();
        for &(at, leg, i) in &arrivals {
            if m.offer(leg, &packets[i], at) == Offer::First {
                got.push(i);
            }
            if leg == 0 || i >= 1000 {
                states.push((i, m.leg_state(0, at), m.leg_state(1, at), m.protected(at)));
            }
        }
        let at = |i: usize| {
            states
                .iter()
                .find(|s| s.0 == i)
                .map(|s| (s.1, s.2, s.3))
                .unwrap()
        };
        assert_eq!(at(500), (LegState::Active, LegState::Absent, false));
        assert_eq!(at(1500), (LegState::Active, LegState::Active, true));
        assert_eq!(at(2020), (LegState::Active, LegState::Active, true));
        assert_eq!(at(2100), (LegState::Silent, LegState::Active, false));
        assert_eq!(at(5500), (LegState::Active, LegState::Active, true));
        // When leg 0 comes back it is 2 ms ahead of leg 1, which was
        // being played: its packets come before leg 1's last two.
        assert!(got.windows(2).all(|w| w[1] > w[0] || w[0] - w[1] <= 2));
        got.sort();
        assert_eq!(
            got,
            (0..n).collect::<Vec<_>>(),
            "nothing lost, nothing twice"
        );
        assert_eq!(m.counts().lost, 0);
        assert_eq!(m.counts().restarts, 0);
        assert_eq!(m.leg_counts(0).lost, 3000);
    }

    /// Legs whose streams differ: leg 1 is a millisecond ahead of the
    /// primary, the primary stops at packet 2000.
    fn disagreeing(leg1: &[Vec<u8>], leg0: &[Vec<u8>]) -> (Merger, Vec<(usize, usize, Offer)>) {
        let n = leg0.len();
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        let arrivals = schedule(n, 48, [MS, 0], |leg, i| leg == 1 || i < 2000);
        let mut results = Vec::new();
        for &(at, leg, i) in &arrivals {
            let packet = if leg == 0 { &leg0[i] } else { &leg1[i] };
            results.push((leg, i, m.offer(leg, packet, at)));
            if (leg, i) == (1, 1500) {
                assert_eq!(m.leg_state(1, at), LegState::Disagrees);
                assert_eq!(m.leg_state(0, at), LegState::Active);
                assert!(!m.protected(at));
            }
        }
        (m, results)
    }

    // Property 6: another SSRC, and another timestamp base, on leg 1.
    #[test]
    fn a_leg_with_another_stream_is_held_back_while_the_primary_is_heard() {
        let n = 3000;
        let primary = stream(1, 500, 0, 48, n);
        for (what, other) in [
            ("ssrc", stream(2, 500, 0, 48, n)),
            ("timestamp", stream(1, 500, 12_345, 48, n)),
        ] {
            let (m, results) = disagreeing(&other, &primary);
            let firsts = firsts(&results);
            // Leg 1 is heard first and played until the primary comes,
            // a millisecond later: that is a restart. Then the primary
            // alone, until it has been silent for 50 ms.
            let silent = (LEG_SILENT_NS / MS) as usize;
            let mut expected = vec![(1, 0)];
            expected.extend((0..2000).map(|i| (0, i)));
            expected.extend((2000 + silent + 1..n).map(|i| (1, i)));
            assert_eq!(firsts, expected, "{what}");
            let held = (2000 + silent) as u64;
            let c = m.leg_counts(1);
            assert_eq!(c.held_back, held, "{what}");
            let (ssrc, timestamp) = if what == "ssrc" { (held, 0) } else { (0, held) };
            assert_eq!(
                (c.ssrc_differs, c.timestamp_differs),
                (ssrc, timestamp),
                "{what}"
            );
            assert_eq!(c.disagreements, 1, "{what}");
            // To the primary, then to leg 1 when the primary went.
            assert_eq!(m.counts().restarts, 2, "{what}");
        }
    }

    // Property 6: other bytes under the same header (here a longer
    // payload) on some of leg 1's copies.
    #[test]
    fn copies_with_other_bytes_are_counted_and_the_primary_wins() {
        let n = 3000;
        let primary = stream(1, 500, 0, 48, n);
        let mut other = primary.clone();
        for (i, packet) in other.iter_mut().enumerate() {
            if i % 100 == 50 {
                packet.extend_from_slice(&[0x55; FRAME_BYTES]);
            }
        }
        let differing = (0..n).filter(|i| i % 100 == 50).count() as u64;
        for leg1_delay in [MS, -MS] {
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let arrivals = schedule(n, 48, [MS, MS + leg1_delay], |_, _| true);
            let mut out = Vec::new();
            for &(at, leg, i) in &arrivals {
                let packet = if leg == 0 { &primary[i] } else { &other[i] };
                if m.offer(leg, packet, at) == Offer::First {
                    out.push((i, packet.clone()));
                }
            }
            assert_eq!(out.len(), n);
            let counted = m.leg_counts(0).payload_differs + m.leg_counts(1).payload_differs;
            assert_eq!(counted, differing, "delay {leg1_delay}");
            assert!(m.leg_counts(1).disagreements >= 1);
            let mut sorted = out.clone();
            sorted.sort();
            for (i, bytes) in &sorted {
                if leg1_delay > 0 || i % 100 != 50 {
                    assert_eq!(bytes, &primary[*i], "packet {i}, delay {leg1_delay}");
                } else {
                    // Leg 1 ahead: its copy went on before the
                    // primary's showed the difference. Only that one:
                    // the next is held back and the primary's taken.
                    assert_eq!(bytes, &other[*i]);
                    assert!(m.counts().held_back > 0);
                }
            }
        }
    }

    // Property 7.
    #[test]
    fn a_sender_restart_on_both_legs_passes_through_as_on_one_leg() {
        let mut packets = stream(1, 100, 0, 48, 1000);
        packets.extend(stream(2, 40_000, 7_777_777, 48, 1000));
        let n = packets.len();
        let receiver = || {
            Receiver::new(ReceiverConfig {
                payload_type: PT,
                encoding: Encoding::L24,
                channels: CH,
                sample_rate: RATE,
                capacity_frames: 1 << 16,
            })
        };
        let mut one = receiver();
        for (i, packet) in packets.iter().enumerate() {
            one.push(packet, i as i64 * MS, None).unwrap();
        }
        for delay in [[0, 0], [3 * MS, 0], [0, 3 * MS]] {
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let arrivals = schedule(n, 48, delay, |_, _| true);
            let results = feed(&mut m, [&packets, &packets], &arrivals);
            let got = indices(&firsts(&results));
            let mut sorted = got.clone();
            sorted.sort();
            assert_eq!(sorted, (0..n).collect::<Vec<_>>(), "{delay:?}");
            // The old stream ends before the new begins, with its first
            // packet.
            let first_new = got.iter().position(|&i| i >= 1000).unwrap();
            assert_eq!(got[first_new], 1000, "{delay:?}");
            assert!(got[first_new..].iter().all(|&i| i >= 1000));
            if delay[0] <= delay[1] {
                assert_eq!(got, (0..n).collect::<Vec<_>>(), "{delay:?}");
            }
            assert_eq!(m.counts().restarts, 1);
            assert_eq!(m.counts().lost, 0);
            for leg in 0..2 {
                assert_eq!(m.leg_counts(leg).ssrc_changes, 1);
                assert_eq!(
                    m.leg_counts(leg).held_back + m.leg_counts(leg).outside_window,
                    if leg == 1 && delay[1] < delay[0] {
                        3
                    } else {
                        0
                    },
                    "{delay:?} leg {leg}"
                );
            }
            // A receiver fed what came out sees what one leg shows it.
            let mut merged = receiver();
            for (k, &i) in got.iter().enumerate() {
                merged.push(&packets[i], k as i64 * MS, None).unwrap();
            }
            let (a, b) = (one.counts(), merged.counts());
            assert_eq!(
                (
                    a.packets,
                    a.lost,
                    a.ssrc_changes,
                    a.sequence_restarts,
                    a.duplicates
                ),
                (
                    b.packets,
                    b.lost,
                    b.ssrc_changes,
                    b.sequence_restarts,
                    b.duplicates
                ),
                "{delay:?}"
            );
        }
    }

    /// One random datagram, sometimes not RTP at all, sometimes another
    /// payload type or not whole frames, mostly near a stream so that
    /// copies, gaps, wraps and restarts are all met.
    fn hostile(rng: &mut Rng, frames: u32, base: &mut (u32, u16, u32), buf: &mut [u8]) -> usize {
        if rng.chance(3) {
            let len = rng.below(40) as usize;
            for b in &mut buf[..len] {
                *b = rng.next() as u8;
            }
            return len;
        }
        if rng.chance(2) {
            *base = (rng.below(3) as u32, rng.next() as u16, rng.next() as u32);
        }
        let (ssrc, sequence, timestamp) = *base;
        let step = rng.below(80) as i64 - 40;
        let (ssrc, sequence, timestamp) = match rng.below(10) {
            0 => (rng.below(4) as u32, rng.next() as u16, rng.next() as u32),
            1 => (ssrc, sequence.wrapping_add(step as u16), rng.next() as u32),
            2 => (
                ssrc ^ 1,
                sequence.wrapping_add(step as u16),
                timestamp.wrapping_add((step as u32).wrapping_mul(frames)),
            ),
            _ => (
                ssrc,
                sequence.wrapping_add(step as u16),
                timestamp.wrapping_add((step as u32).wrapping_mul(frames)),
            ),
        };
        if rng.chance(40) {
            *base = (ssrc, sequence, timestamp);
        }
        RtpHeader {
            marker: rng.chance(5),
            payload_type: if rng.chance(3) { PT + 1 } else { PT },
            sequence,
            timestamp,
            ssrc,
        }
        .write(buf);
        let payload = match rng.below(10) {
            0 => rng.below(4 * FRAME_BYTES as u64) as usize,
            1 => 0,
            _ => frames as usize * FRAME_BYTES,
        };
        for b in &mut buf[HEADER_LEN..HEADER_LEN + payload] {
            *b = if rng.chance(10) {
                rng.next() as u8
            } else {
                0x11
            };
        }
        if rng.chance(2) {
            buf[0] |= 0x20 | (rng.below(4) as u8);
        }
        HEADER_LEN + payload
    }

    // Property 8.
    #[test]
    fn hostile_input_never_panics_grows_or_comes_out_twice_or_out_of_order() {
        let classes = [ReceiverClass::A, ReceiverClass::B, ReceiverClass::C];
        let mut buf = vec![0u8; 2048];
        for case in 0..300u64 {
            let mut rng = Rng(0x9E37_79B9 ^ case.wrapping_mul(0x1000_0001));
            let frames = [6, 48][rng.below(2) as usize];
            let class = classes[rng.below(3) as usize];
            let mut m = Merger::new(MergeConfig {
                legs: 1 + rng.below(MAX_LEGS as u64) as usize,
                ..config(class, rng.chance(50), frames)
            });
            let legs = m.legs.len() as u64;
            let memory = m.memory_bytes();
            let bound = m.bound_frames();
            let mut emitted: HashMap<(u32, u16, u32), u64> = HashMap::new();
            let mut now: i64 = rng.next() as i64;
            let mut base = (1, rng.next() as u16, rng.next() as u32);
            for _ in 0..3000 {
                now = now.wrapping_add(rng.below(6 * MS as u64) as i64 - 2 * MS);
                let len = hostile(&mut rng, frames, &mut base, &mut buf);
                let leg = rng.below(legs) as usize;
                let (newest, _) = m.newest();
                let restarts = m.counts().restarts;
                let before = EVENTS.with(Cell::get);
                COUNTING.with(|c| c.set(true));
                let offer = m.offer(leg, &buf[..len], now);
                COUNTING.with(|c| c.set(false));
                assert_eq!(
                    EVENTS.with(Cell::get),
                    before,
                    "case {case}: offer allocated"
                );
                if offer != Offer::First {
                    continue;
                }
                let h = m
                    .usable(&buf[..len])
                    .expect("only usable packets are First");
                let key = (h.ssrc, h.sequence, h.timestamp);
                let after = m.counts().restarts;
                if let Some(&at) = emitted.get(&key) {
                    assert!(
                        at < after,
                        "case {case}: {key:?} out twice with no restart between"
                    );
                }
                emitted.insert(key, after);
                if after == restarts {
                    if let Some(newest) = newest {
                        let k = continues(newest, h).expect("in order or a restart");
                        assert!(k > 0 || behind(newest, h) <= bound, "case {case}: {k} back");
                    }
                }
            }
            assert_eq!(m.memory_bytes(), memory);
            let mut firsts = 0;
            for leg in 0..legs as usize {
                let c = m.leg_counts(leg);
                assert_eq!(
                    c.packets,
                    c.first + c.copies + c.outside_window + c.held_back,
                    "case {case} leg {leg}"
                );
                firsts += c.first;
            }
            assert_eq!(firsts, m.counts().first);
        }
    }
}
