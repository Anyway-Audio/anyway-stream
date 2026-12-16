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
//! * a packet further behind the stream than the receiver's ring reaches
//!   stops here ([`Offer::Stale`]): the receiver could not store it
//!   either. One behind by more than the receiver class's bound on the
//!   difference between the paths, but within the ring, goes on and is
//!   counted ([`LegCounts::beyond_bound`]);
//! * a packet that would jump the stream ahead, or move it elsewhere, is
//!   held back ([`Offer::HeldBack`]) until another leg confirms it, as
//!   the guarantees below say;
//! * a leg whose copy carried other bytes than another leg's under the
//!   same header is dealt with as [`MergeConfig::on_disagreement`] says:
//!   by default the primary's bytes win and the higher leg is held down
//!   for [`HOLD_DOWN_COPIES`] agreeing copies in a row; under
//!   [`Disagreement::Stop`] nothing more is handed on ([`Offer::Stopped`])
//!   until [`Merger::reset`];
//! * what the receiver could not use anyway (not RTP, another payload
//!   type, not whole frames) goes on untouched ([`Offer::Pass`]), for the
//!   receiver to count as it does today.
//!
//! # What the merger guarantees, and what it cannot
//!
//! ST 2022-7 protects a stream against loss on a leg. It cannot protect
//! against a leg that lies: with two legs and nothing authenticated,
//! nobody can tell which copy's bytes are true, nor which leg is late and
//! which early (a liar can forge predictable audio, such as silence,
//! before it is sent). So the merger defends against loss, delay and
//! faulty devices, and leaves lying legs to the [`Disagreement::Stop`]
//! policy and, later, to authenticated audio. On either leg:
//!
//! * G2. A packet that continues the stream handed on goes on at its own
//!   offer, whatever the other leg does: never held for being early, nor
//!   for another leg being late. Continues: no further ahead of where the
//!   stream is due than the class's bound and a packet, the stream
//!   counting as moving on in real time since its newest packet came (so
//!   a gap both legs lost is no jump). Each leg's lag behind where the
//!   stream was due is measured, as a statistic only
//!   ([`LegCounts::lag_ns`], [`LegCounts::beyond_bound`]).
//! * Jumps. A packet further ahead than that is a discontinuity: held
//!   back and counted ([`LegCounts::jumps_held`]) until another leg
//!   confirms it, by bringing the same packet, or by carrying the same
//!   stream within the ring of it (so a leg faster than another by more
//!   than the bound, back from an outage, is not held behind it), or
//!   until no other leg has been heard for the leg-loss time. A stray or
//!   crafted packet that would leave the other legs behind the ring is
//!   held.
//! * G3. Copies with other bytes: by default the primary's bytes win,
//!   counted and said ([`LegCounts::payload_differs`],
//!   [`LegCounts::disagreements`]), and the other leg is held down. A
//!   lying leg's copy that comes before the honest one is handed on
//!   before anything can know. Under [`Disagreement::Stop`], nothing is
//!   handed on after the first copy found to differ came: an attacker can
//!   silence the stream but substitutes nothing beyond the packets
//!   already handed on.
//! * G4. A leg takes the stream elsewhere (another SSRC, a restart, back
//!   to the old stream) only when another leg brings the same packet or
//!   run, or no other leg has been heard for the leg-loss time
//!   ([`LEG_SILENT_NS`], 50 ms, or 20 packet times if longer). Two legs
//!   heard with two stories: neither is believed. So on a sender restart
//!   one leg sees first, its packets are held until the other leg
//!   confirms (or falls silent); held packets are not kept as bytes, and
//!   the slower leg's copies bring them ([`LegCounts::ssrc_differs`],
//!   [`LegCounts::timestamp_differs`]). At the opening only, before two
//!   legs agree, the primary's stream wins. Two legs heard on two other
//!   streams than the one handed on, with nothing handed on, would be
//!   silence for as long as both stay heard: after [`DISAGREE_AFTER_NS`]
//!   (1 s) the primary is believed, said and counted
//!   ([`MergeCounts::primary_believed`]), or under [`Disagreement::Stop`]
//!   the merge stops.
//!
//! What a lying leg can still do, plainly (the default policy does not
//! defend against it; [`Disagreement::Stop`] turns byte disagreements into
//! a stop; only authenticated audio defends fully):
//!
//! * Carry the stream ahead: one step up to the ring ahead while the
//!   other leg carries the stream, or chained steps each within the bound
//!   at the stream's rate, so that the honest leg's packets come behind
//!   the stream and, past the ring, are stale.
//! * Substitute audio with copies that come first; as the primary, win
//!   every disagreement and hold the honest leg down.
//! * Take the stream elsewhere during a 50 ms outage of the honest leg
//!   (G4's silence), and keep it until it goes quiet.
//!
//! A packet is known by its SSRC, sequence number and timestamp, compared
//! in full, in a table of fixed size indexed by sequence number. The table
//! spans the receiver's ring and twice the class's bound, in packets, and
//! at least 1,024 slots. Memory is fixed at construction;
//! [`Merger::offer`] allocates nothing.
//!
//! A sender restart is kept as a single-leg receiver sees it: the new
//! stream comes out once, from its first packet that two legs agree on
//! (or that one leg brings while no other is heard), and the receiver's
//! own restart handling runs on it. Stragglers of the stream as it was
//! before the restart are the old stream, as the receiver's tracker has
//! them; they are dropped, not handed on twice.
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
/// taken to disagree with the stream (see [`LegState::Disagrees`]).
pub(crate) const DISAGREE_AFTER_NS: i64 = 1_000_000_000;

/// Agreeing copies in a row a leg must bring, after one of its copies
/// carried other bytes, before its packets are handed on again: the run
/// the receiver itself asks of a new sender before believing it (50
/// packets, `receiver::RESTART_AFTER`). Any copy that differs again
/// starts the count over, so a leg that alternates good and bad copies
/// stays held.
pub(crate) const HOLD_DOWN_COPIES: u32 = 50;

/// Sequence numbers a leg's own tracking remembers: as the receiver's.
const SEEN: usize = 1024;

/// Fewest and most slots in the table of packets seen.
const MIN_SLOTS: usize = 1024;
const MAX_SLOTS: usize = 32768;

/// Frames the stream may move on within one epoch of the table, so that
/// timestamps compared within it never wrap (2^30, 6.2 hours at 48 kHz).
const EPOCH_FRAMES: u64 = 1 << 30;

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

/// What the merger does when two legs' copies of one packet (same SSRC,
/// sequence number and timestamp) carry other bytes. With two legs and
/// nothing authenticated, nobody can tell which copy is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Disagreement {
    /// The primary's (leg 0's) bytes win: the higher leg is held down
    /// for [`HOLD_DOWN_COPIES`] agreeing copies, and the disagreement is
    /// counted and said. A lying primary wins.
    #[default]
    PrimaryWins,
    /// Trust neither: from the first copy found to differ, nothing more
    /// is handed on ([`Offer::Stopped`]) until [`Merger::reset`], for the
    /// session to stop the stream and say why. What a lying leg can get
    /// handed on is bounded by what was handed on before that copy came.
    Stop,
    // Room for a third: packets authenticated, so the true copy is known.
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
    /// Frames in a packet, as described.
    pub(crate) packet_frames: u32,
    /// The receiver's ring, in frames: a packet further behind the stream
    /// than this could not be stored, and is the window.
    pub(crate) ring_frames: usize,
    /// What to do when copies disagree in bytes.
    pub(crate) on_disagreement: Disagreement,
}

/// What became of a packet offered to the merger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offer {
    /// The first copy: hand it to the receiver.
    First,
    /// A copy of a packet already handed on (or held back): drop it.
    Copy,
    /// Behind the stream by more than the ring holds, or a straggler of
    /// the stream as it was before a restart: drop it.
    Stale,
    /// Held back (see the [module](self) documentation): drop it.
    HeldBack,
    /// Not a packet the receiver can use: hand it on unchanged, for the
    /// receiver to count as rejected as it would from one leg.
    Pass,
    /// Copies disagreed under [`Disagreement::Stop`]: nothing is handed on
    /// until [`Merger::reset`]. Drop it.
    Stopped,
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
    /// Held down after its bytes differed, or held back for
    /// [`DISAGREE_AFTER_NS`] for another stream, or the merge stopped
    /// under [`Disagreement::Stop`].
    Disagrees,
}

/// What came on one leg. Its own loss, reordering and restarts are counted
/// from its own packets alone, exactly as
/// [`crate::receiver::ReceiveCounts`] counts them for a single stream.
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
    /// Packets and copies more than the class's bound behind the stream,
    /// but within the ring: a leg that late protects less than the class
    /// claims.
    pub(crate) beyond_bound: u64,
    /// Packets dropped as [`Offer::HeldBack`], for any reason below.
    pub(crate) held_back: u64,
    /// Held back for another SSRC than the stream's.
    pub(crate) ssrc_differs: u64,
    /// Held back for the same SSRC with a sequence and timestamp that do
    /// not continue the stream (another timestamp or sequence base).
    pub(crate) timestamp_differs: u64,
    /// Held back for jumping further ahead than the class's bound (and a
    /// packet) of where the stream is due, until another leg confirms the
    /// jump or falls silent (G4).
    pub(crate) jumps_held: u64,
    /// Held back while held down after its bytes differed.
    pub(crate) held_down: u64,
    /// Copies whose bytes (header extension, payload or its length)
    /// differ from another leg's copy under the same SSRC, sequence and
    /// timestamp.
    pub(crate) payload_differs: u64,
    /// Times the leg was found to disagree: held down, or held back for
    /// [`DISAGREE_AFTER_NS`]. Counted once each time.
    pub(crate) disagreements: u64,
    /// Packets passed on as [`Offer::Pass`].
    pub(crate) unusable: u64,
    /// Packets refused as [`Offer::Stopped`] once taken on the leg.
    pub(crate) stopped: u64,
    /// The leg's arrival jitter, as RFC 3550 defines it, in nanoseconds.
    pub(crate) jitter_ns: f64,
    /// How far behind where the stream was due its packets came, smoothed
    /// as the jitter is, in nanoseconds: a statistic only. Near zero for
    /// the leg the stream comes from, about the path differential for a
    /// slower one; more than the class's bound means it protects less
    /// than the class claims (see `beyond_bound`).
    pub(crate) lag_ns: f64,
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
    /// Packets skipped by every leg: what will play as silence. A packet
    /// that came, too late to keep, is not counted here.
    pub(crate) lost: u64,
    /// Packets that came behind a later one: a leg's reordering, or a
    /// repair by a slower leg.
    pub(crate) reordered: u64,
    /// Times the stream handed on restarted (new SSRC, sequence or
    /// timestamps), as the receiver will see them.
    pub(crate) restarts: u64,
    /// Packets of the stream as it was before the last restart.
    pub(crate) old_stream: u64,
    /// Packets refused as [`Offer::Stopped`].
    pub(crate) stopped: u64,
    /// Times the primary's stream was believed after two legs were heard
    /// on two other streams than the one handed on for
    /// [`DISAGREE_AFTER_NS`].
    pub(crate) primary_believed: u64,
}

/// A packet's identity and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Head {
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
    frames: u32,
}

/// How many packets of `frames` on from `from` a packet is, if its
/// timestamp moved by as many packets as its sequence number did (modulo
/// 2^16).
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

/// A stream's newest packet and which sequence numbers came. With no
/// fixed packet size this is the receiver's own tracker (`receiver.rs`,
/// `Tracker`), rule for rule, so that a leg's counts are what the receiver
/// would count of that leg alone; clearing is O(1) (by epoch). With a
/// fixed size (the merged stream) a packet's place in the stream is its
/// timestamp over that size, the same for every packet, so "continues"
/// is an equivalence and two copies of one stream never part.
#[derive(Clone)]
struct Track {
    fixed_frames: Option<u32>,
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
    fn new(fixed_frames: Option<u32>) -> Self {
        Track {
            fixed_frames,
            newest: None,
            old: None,
            seen: vec![UNSEEN; SEEN].into_boxed_slice(),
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

    fn continues(&self, from: Head, to: Head) -> Option<i64> {
        if from.ssrc != to.ssrc {
            return None;
        }
        match self.fixed_frames {
            Some(frames) => steps(from, to, frames),
            None => steps(from, to, from.frames).or_else(|| steps(from, to, to.frames)),
        }
    }

    fn mark(&self, sequence: u16) -> u32 {
        (self.epoch as u32) << 16 | sequence as u32
    }

    /// No stream seen yet, counts kept.
    fn restart(&mut self) {
        self.newest = None;
        self.old = None;
        self.forget();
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
        if let Some(k) = self.continues(newest, h) {
            return if k > 0 { Rel::Ahead(k) } else { Rel::Behind(k) };
        }
        match self.old.and_then(|old| self.continues(old, h)) {
            Some(k) => Rel::Old(k),
            None => Rel::Disc,
        }
    }

    fn take(&mut self, rel: Rel, h: Head) {
        let at = h.sequence as usize % SEEN;
        match rel {
            Rel::Start => {
                self.forget();
                self.newest = Some(h);
            }
            Rel::Ahead(k) => {
                let from = self.newest.map_or(h.sequence, |n| n.sequence);
                for skipped in 1..k.min(SEEN as i64) {
                    let i = from.wrapping_add(skipped as u16) as usize % SEEN;
                    self.seen[i] = UNSEEN;
                }
                self.lost += (k - 1) as u64;
                self.newest = Some(h);
            }
            Rel::Behind(k) => {
                let remembered = -k < SEEN as i64;
                if remembered && self.seen[at] == self.mark(h.sequence) {
                    self.duplicates += 1;
                    return;
                }
                self.lost = self.lost.saturating_sub(1);
                self.reordered += 1;
                if !remembered {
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
    /// The table's epoch when it was written.
    epoch: u16,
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
        epoch: 0,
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

/// Why a packet was held back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    Ssrc,
    Timestamp,
    Jump,
    Down,
}

#[derive(Clone)]
struct Leg {
    track: Track,
    counts: LegCounts,
    /// Last packet taken, at all.
    heard: Option<i64>,
    last_arrival: Option<(i64, u32)>,
    /// Held back for another stream, with nothing agreeing since.
    differs_since: Option<i64>,
    /// Counted in `disagreements` for the current run of being held back.
    told: bool,
    /// Agreeing copies still owed after its bytes differed.
    hold_down: u32,
    /// The first and the latest packet of the run it is held back for
    /// (another stream, or a jump), and its length: a packet of that run
    /// from another leg confirms it.
    candidate: Option<(Head, Head, u32)>,
    /// Another leg brought a packet of that run.
    candidate_confirmed: bool,
}

impl Leg {
    fn new() -> Self {
        Leg {
            track: Track::new(None),
            counts: LegCounts::default(),
            heard: None,
            last_arrival: None,
            differs_since: None,
            told: false,
            hold_down: 0,
            candidate: None,
            candidate_confirmed: false,
        }
    }

    /// It brought a packet handed on: it follows the stream, and the run
    /// it was held back for is done if the stream is now that run's (a
    /// late packet of the stream before a restart leaves it pending).
    fn follows(&mut self, merged: &Track, h: Head) {
        self.differs_since = None;
        self.told = false;
        if self
            .candidate
            .is_some_and(|(first, _, _)| merged.continues(first, h).is_some())
        {
            self.candidate = None;
            self.candidate_confirmed = false;
        }
    }
}

/// Merges the legs of one stream (see the [module](self) documentation).
#[derive(Clone)]
pub(crate) struct Merger {
    config: MergeConfig,
    /// [`HOLD_DOWN_COPIES`] and [`DISAGREE_AFTER_NS`]; the tests shorten
    /// them, with the leg-loss time and the table, to search small cases.
    hold_down_copies: u32,
    disagree_after_ns: i64,
    /// The class's bound, in frames.
    bound_frames: i64,
    /// The ring, in frames.
    window_frames: i64,
    silent_ns: i64,
    table: Box<[Entry]>,
    /// The stream handed on.
    merged: Track,
    legs: Box<[Leg]>,
    counts: MergeCounts,
    /// Bumped at each restart handed on: entries of an earlier epoch are
    /// the old stream's.
    epoch: u16,
    /// The packet the current epoch began with: nothing before it in the
    /// stream is handed on again.
    epoch_start: Option<Head>,
    /// Frames the stream moved on in this epoch.
    advanced: u64,
    /// Two legs have agreed on a packet of this epoch.
    confirmed: bool,
    /// This epoch is the first stream heard: until two legs agree on it,
    /// the primary's stream may take its place.
    opening: bool,
    /// Last packet handed on.
    last_first: Option<i64>,
    /// When the stream's newest packet handed on came, and on which leg.
    newest_at: Option<i64>,
    newest_by: usize,
    /// Copies disagreed under [`Disagreement::Stop`].
    stopped: bool,
}

impl Merger {
    /// A merger for `config.legs` legs. Panics if that is 0 or more than
    /// [`MAX_LEGS`], or if the frame size, packet size, rate or ring is 0.
    pub(crate) fn new(config: MergeConfig) -> Self {
        assert!(
            (1..=MAX_LEGS).contains(&config.legs),
            "1 to {MAX_LEGS} legs, not {}",
            config.legs
        );
        assert!(
            config.frame_bytes > 0
                && config.packet_frames > 0
                && config.sample_rate > 0
                && config.ring_frames > 0
        );
        let bound_ns = config.class.pd_bound_ns(config.hbr) as u128;
        let rate = config.sample_rate as u128;
        let bound_frames = (bound_ns * rate).div_ceil(1_000_000_000) as i64;
        let window_frames = config.ring_frames.min(i32::MAX as usize) as i64;
        let packet_ns = config.packet_frames as i64 * 1_000_000_000 / config.sample_rate as i64;
        let slots = slots(bound_frames, window_frames, config.packet_frames);
        Merger {
            config,
            hold_down_copies: HOLD_DOWN_COPIES,
            disagree_after_ns: DISAGREE_AFTER_NS,
            bound_frames,
            window_frames,
            silent_ns: LEG_SILENT_NS.max(20 * packet_ns),
            table: vec![Entry::EMPTY; slots].into_boxed_slice(),
            merged: Track::new(Some(config.packet_frames)),
            legs: (0..config.legs).map(|_| Leg::new()).collect(),
            counts: MergeCounts::default(),
            epoch: 0,
            epoch_start: None,
            advanced: 0,
            confirmed: false,
            opening: true,
            last_first: None,
            newest_at: None,
            newest_by: 0,
            stopped: false,
        }
    }

    /// Whether copies disagreed under [`Disagreement::Stop`], so that
    /// nothing is handed on until [`Merger::reset`].
    pub(crate) fn stopped(&self) -> bool {
        self.stopped
    }

    /// Starts afresh, as if new, keeping the counts and the memory: the
    /// way out of [`Merger::stopped`]. The next packet is a stream's
    /// first.
    pub(crate) fn reset(&mut self) {
        self.table.fill(Entry::EMPTY);
        self.merged.restart();
        for l in self.legs.iter_mut() {
            l.track.restart();
            l.heard = None;
            l.last_arrival = None;
            l.differs_since = None;
            l.told = false;
            l.hold_down = 0;
            l.candidate = None;
            l.candidate_confirmed = false;
        }
        self.epoch = 0;
        self.epoch_start = None;
        self.advanced = 0;
        self.confirmed = false;
        self.opening = true;
        self.last_first = None;
        self.newest_at = None;
        self.stopped = false;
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
        let t = &self.merged;
        MergeCounts {
            lost: t.lost,
            reordered: t.reordered,
            restarts: t.ssrc_changes + t.sequence_restarts + t.timestamp_jumps,
            old_stream: t.old_stream,
            ..self.counts
        }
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
            Some(_) if self.stopped || l.hold_down > 0 || l.told => LegState::Disagrees,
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
        if self.stopped {
            self.legs[leg].heard = Some(arrival_ns);
            self.counts.stopped += 1;
            return Offer::Stopped;
        }
        let Some(h) = self.usable(packet) else {
            self.legs[leg].counts.unusable += 1;
            self.counts.passed += 1;
            return Offer::Pass;
        };
        let digest = digest(packet);
        let now = arrival_ns;
        self.heard(leg, h, now);

        let slot = h.sequence as usize & (self.table.len() - 1);
        let entry = self.table[slot];
        // Another leg already brought this very packet, held back: this
        // copy confirms it.
        let mut confirmed = false;
        if entry.holds(h) {
            let first = entry.first_by as usize;
            let same = entry.hash == digest;
            if entry.flags & EMITTED != 0 || (first == leg && same) {
                return self.copy(leg, slot, h, digest);
            }
            // Held back, and another leg's copy agrees: confirmed. One
            // with other bytes confirms nothing, and is judged afresh.
            if first != leg {
                self.compare(first, leg, same);
                if self.stopped {
                    self.legs[leg].counts.stopped += 1;
                    self.counts.stopped += 1;
                    return Offer::Stopped;
                }
                confirmed = same;
                // Two legs agree on a packet of the stream: the opening is
                // over (G4), as for a copy of one handed on.
                if same && entry.epoch == self.epoch {
                    self.confirmed = true;
                }
            }
        }

        let rel = self.merged.relate(h);
        self.measure(leg, h, rel, now);
        match rel {
            Rel::Start => self.emit(leg, slot, h, Rel::Start, digest, now, confirmed),
            Rel::Ahead(k) => {
                // Continuing the stream goes on at once. A jump further
                // ahead than the bound is a discontinuity: G4.
                let confirmed = self.confirm(leg, h, confirmed);
                if self.jumps(h, now)
                    && !self.believed(leg, now, confirmed, Some(h))
                    && !self.carried_near(leg, h, now)
                {
                    return self.hold(leg, slot, h, digest, now, Hold::Jump);
                }
                self.emit(leg, slot, h, Rel::Ahead(k), digest, now, confirmed)
            }
            Rel::Behind(k) => {
                let newest = self.merged.newest.unwrap_or(h);
                let late = behind(newest, h);
                let before_epoch = self
                    .epoch_start
                    .and_then(|start| self.merged.continues(start, h))
                    .is_some_and(|k| k < 0);
                if before_epoch || -k >= self.table.len() as i64 || late > self.window_frames {
                    // Arrived, too late to keep: not lost.
                    self.merged.take(Rel::Behind(k), h);
                    return self.stale(leg);
                }
                if late > self.bound_frames {
                    self.legs[leg].counts.beyond_bound += 1;
                }
                self.emit(leg, slot, h, Rel::Behind(k), digest, now, confirmed)
            }
            // The old stream, while the new one is heard: as the
            // receiver's tracker has it. Once the new one has stopped, the
            // old one coming on is a restart back to it.
            Rel::Old(k) if self.stream_heard(now) => {
                self.merged.take(Rel::Old(k), h);
                let other = self.merged.newest.is_some_and(|n| n.ssrc != h.ssrc);
                let why = if other { Hold::Ssrc } else { Hold::Timestamp };
                self.hold(leg, slot, h, digest, now, why)
            }
            Rel::Old(_) | Rel::Disc => {
                let confirmed = self.confirm(leg, h, confirmed);
                // Ruling 3: at the opening only, the primary's stream wins
                // over one no other leg has agreed on yet.
                let opening = leg == 0 && self.opening && !self.confirmed;
                if self.believed(leg, now, confirmed, Some(h)) || opening {
                    return self.emit(leg, slot, h, Rel::Disc, digest, now, confirmed);
                }
                // Two legs heard on two other streams than the one handed
                // on, none of it handed on: silence for as long as both
                // stay heard. After DISAGREE_AFTER_NS the primary is
                // believed (said and counted), or under Stop the merge
                // stops.
                let stuck = leg == 0
                    && !self.stream_heard(now)
                    && self.legs[0]
                        .differs_since
                        .is_some_and(|since| now.saturating_sub(since) >= self.disagree_after_ns);
                if stuck {
                    let l = &mut self.legs[0];
                    if !l.told {
                        l.told = true;
                        l.counts.disagreements += 1;
                    }
                    if self.config.on_disagreement == Disagreement::Stop {
                        self.stopped = true;
                        self.legs[0].counts.stopped += 1;
                        self.counts.stopped += 1;
                        return Offer::Stopped;
                    }
                    self.counts.primary_believed += 1;
                    return self.emit(leg, slot, h, Rel::Disc, digest, now, true);
                }
                let other = self.merged.newest.is_some_and(|n| n.ssrc != h.ssrc);
                let why = if other { Hold::Ssrc } else { Hold::Timestamp };
                self.hold(leg, slot, h, digest, now, why)
            }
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

    /// The stream's newest packet handed on, moved on in real time since it
    /// came: where a packet arriving at `now` is due, in frames ahead of
    /// that newest one. Scaled by 1e9 (frames times nanoseconds a second).
    fn due(&self, now: i64) -> Option<(Head, i128)> {
        let (newest, at) = (self.merged.newest?, self.newest_at?);
        Some((
            newest,
            now.saturating_sub(at) as i128 * self.config.sample_rate as i128,
        ))
    }

    /// Whether `h`, ahead of the stream, is further ahead of where the
    /// stream is due than the class's bound and a packet: a jump.
    fn jumps(&self, h: Head, now: i64) -> bool {
        let Some((newest, due)) = self.due(now) else {
            return false;
        };
        let reach = self.bound_frames + self.config.packet_frames as i64;
        -behind(newest, h) as i128 * 1_000_000_000 > due + reach as i128 * 1_000_000_000
    }

    /// Whether another leg heard carries `h`'s stream and has got within
    /// the ring of `h` (its own newest packet, or the stream's newest it
    /// brought): it confirms a jump (G4) that leaves none of its packets
    /// stale. So a leg faster than another by more than the bound (back
    /// from an outage, or after a restart the slower leg confirmed) is
    /// never held behind it; a stray packet or a crafted one that would
    /// leave the other legs behind the ring is.
    fn carried_near(&self, leg: usize, h: Head, now: i64) -> bool {
        let near =
            |n: Head| self.merged.continues(n, h).is_some() && -behind(n, h) <= self.window_frames;
        if self.newest_by != leg
            && self.within(self.newest_at, now)
            && self.merged.newest.is_some_and(near)
        {
            return true;
        }
        self.legs.iter().enumerate().any(|(j, l)| {
            j != leg
                && self.within(l.heard, now)
                && l.track.newest.is_some_and(|n| {
                    self.merged.continues(n, h).is_some() && -behind(n, h) <= self.window_frames
                })
        })
    }

    /// The leg's lag behind where the stream is due, a statistic only.
    fn measure(&mut self, leg: usize, h: Head, rel: Rel, now: i64) {
        if !matches!(rel, Rel::Ahead(_) | Rel::Behind(_)) {
            return;
        }
        let Some((newest, due)) = self.due(now) else {
            return;
        };
        let rate = self.config.sample_rate as i128;
        let lag = (due + behind(newest, h) as i128 * 1_000_000_000) / rate;
        let l = &mut self.legs[leg].counts;
        l.lag_ns += (lag as f64 - l.lag_ns) / 16.0;
    }

    fn within(&self, at: Option<i64>, now: i64) -> bool {
        at.is_some_and(|at| now.saturating_sub(at) <= self.silent_ns)
    }

    /// Whether the stream handed on is still coming.
    fn stream_heard(&self, now: i64) -> bool {
        self.within(self.last_first, now)
    }

    /// Whether `h` belongs to the run from `first` to `last`: it goes on
    /// from `first`, no further past `last` than the class bound.
    fn in_run(&self, (first, last): (Head, Head), h: Head) -> bool {
        let reach = self.bound_frames / self.config.packet_frames as i64 + 1;
        let span = self.merged.continues(first, last).unwrap_or(0);
        self.merged
            .continues(first, h)
            .is_some_and(|k| (0..=span + reach).contains(&k))
    }

    /// The run of packets leg `leg` is held back for, with `h`.
    fn run_with(&self, leg: usize, h: Head) -> (Head, u32) {
        match self.legs[leg].candidate {
            Some((first, last, run)) if self.in_run((first, last), h) => {
                (first, run.saturating_add(1))
            }
            _ => (h, 1),
        }
    }

    /// Guarantee G4: whether a packet that would move the stream elsewhere
    /// may. Only if another leg brought it too (`confirmed`, or the run
    /// this leg is held back for was confirmed), or no other leg has been
    /// heard at all for the leg-loss time. Two legs heard with two
    /// stories: neither is believed.
    fn believed(&self, leg: usize, now: i64, confirmed: bool, h: Option<Head>) -> bool {
        let own_confirmed = |h: Head| {
            let l = &self.legs[leg];
            l.candidate_confirmed
                && l.candidate
                    .is_some_and(|(first, last, _)| self.in_run((first, last), h))
        };
        if confirmed || h.is_some_and(own_confirmed) {
            return true;
        }
        !self
            .legs
            .iter()
            .enumerate()
            .any(|(j, l)| j != leg && self.within(l.heard, now))
    }

    /// Whether `h` belongs to the run another leg is held back for: two
    /// legs then agree on where the stream went.
    fn agrees_with_another(&self, leg: usize, h: Head) -> Option<usize> {
        self.legs.iter().enumerate().position(|(j, l)| {
            j != leg
                && l.candidate
                    .is_some_and(|(first, last, _)| self.in_run((first, last), h))
        })
    }

    /// Whether another leg confirms `h`: by the same packet (`by_copy`), or
    /// by being held back for a run `h` belongs to. That leg's run is then
    /// confirmed too, so its next packet goes on even if `leg` may not
    /// (held down).
    fn confirm(&mut self, leg: usize, h: Head, by_copy: bool) -> bool {
        match self.agrees_with_another(leg, h) {
            Some(j) => {
                self.legs[j].candidate_confirmed = true;
                true
            }
            None => by_copy,
        }
    }

    /// A copy of a packet already handed on (or held back by this leg).
    fn copy(&mut self, leg: usize, slot: usize, h: Head, digest: u64) -> Offer {
        let entry = &mut self.table[slot];
        entry.seen_by |= 1 << leg;
        let (first, same, current) = (
            entry.first_by as usize,
            entry.hash == digest,
            entry.epoch == self.epoch,
        );
        self.legs[leg].counts.copies += 1;
        self.counts.copies += 1;
        if let Some(newest) = self.merged.newest {
            if current && behind(newest, h) > self.bound_frames {
                self.legs[leg].counts.beyond_bound += 1;
            }
        }
        if first != leg {
            self.compare(first, leg, same);
            if current {
                self.confirmed = true;
            }
        }
        Offer::Copy
    }

    /// Two legs' copies of one packet met: `same` if their bytes agree.
    /// The primary's bytes win: the higher leg is the one held down.
    fn compare(&mut self, a: usize, b: usize, same: bool) {
        let suspect = a.max(b);
        if same {
            // Both follow the stream; a run either is held back for
            // stays, to be confirmed or not on its own, but neither leg is
            // on another stream alone.
            for l in [a, b] {
                let l = &mut self.legs[l];
                l.hold_down = l.hold_down.saturating_sub(1);
                l.differs_since = None;
                l.told = false;
            }
            return;
        }
        self.legs[b].counts.payload_differs += 1;
        if self.config.on_disagreement == Disagreement::Stop {
            self.stopped = true;
        }
        let l = &mut self.legs[suspect];
        if l.hold_down == 0 {
            l.counts.disagreements += 1;
        }
        l.hold_down = self.hold_down_copies;
    }

    fn stale(&mut self, leg: usize) -> Offer {
        self.legs[leg].counts.outside_window += 1;
        self.counts.stale += 1;
        Offer::Stale
    }

    /// Whether `slot` may take another packet: not while it holds one
    /// handed on in this epoch that the ring could still hold.
    fn free(&self, slot: usize) -> bool {
        let e = self.table[slot];
        if e.first_by == EMPTY || e.flags & EMITTED == 0 || e.epoch != self.epoch {
            return true;
        }
        let Some(newest) = self.merged.newest else {
            return true;
        };
        let late = newest.timestamp.wrapping_sub(e.timestamp) as i32 as i64;
        !(0..=self.window_frames).contains(&late)
    }

    fn hold(
        &mut self,
        leg: usize,
        slot: usize,
        h: Head,
        digest: u64,
        now: i64,
        why: Hold,
    ) -> Offer {
        if matches!(why, Hold::Down | Hold::Jump) {
            // Kept, not handed on: another leg's copy of the very packet is
            // compared with it, and confirms a jump.
            let entry = self.table[slot];
            if entry.holds(h) {
                self.table[slot].seen_by |= 1 << leg;
            } else if self.free(slot) {
                self.replace(slot, h, digest, leg, 0, 0);
            }
        }
        if matches!(why, Hold::Ssrc | Hold::Timestamp) {
            // A run another leg's packets may confirm (G4).
            let (first, run) = self.run_with(leg, h);
            let l = &mut self.legs[leg];
            if run == 1 {
                // Another run: what confirmed the last one says nothing
                // of this.
                l.candidate_confirmed = false;
            }
            l.candidate = Some((first, h, run));
        }
        let l = &mut self.legs[leg];
        l.counts.held_back += 1;
        self.counts.held_back += 1;
        match why {
            Hold::Ssrc => l.counts.ssrc_differs += 1,
            Hold::Timestamp => l.counts.timestamp_differs += 1,
            Hold::Jump => l.counts.jumps_held += 1,
            Hold::Down => {
                l.counts.held_down += 1;
                return Offer::HeldBack;
            }
        }
        let since = *l.differs_since.get_or_insert(now);
        if !l.told && now.saturating_sub(since) >= self.disagree_after_ns {
            l.told = true;
            l.counts.disagreements += 1;
        }
        Offer::HeldBack
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(
        &mut self,
        leg: usize,
        slot: usize,
        h: Head,
        rel: Rel,
        digest: u64,
        now: i64,
        confirmed: bool,
    ) -> Offer {
        // Held down, a leg's packet goes on only if another leg brought it
        // with the same bytes, or no other leg is heard.
        if self.legs[leg].hold_down > 0 && !self.believed(leg, now, confirmed, None) {
            return self.hold(leg, slot, h, digest, now, Hold::Down);
        }
        let carried = {
            let e = self.table[slot];
            if e.holds(h) {
                e.seen_by
            } else {
                0
            }
        };
        // A restart begins an epoch, in which the old stream's entries
        // are dead. Otherwise, only a stream that does not hold together
        // in its own numbers finds its slot taken: never hand on what may
        // come again, nor move the stream for it.
        if carried == 0 && !matches!(rel, Rel::Start | Rel::Disc) && !self.free(slot) {
            if let Rel::Behind(_) = rel {
                self.merged.take(rel, h);
            }
            return self.stale(leg);
        }
        match rel {
            // Nothing came before the first packet: only a restart has a
            // past to keep out.
            Rel::Start => {
                self.new_epoch(h, confirmed);
                self.epoch_start = None;
                self.opening = true;
            }
            Rel::Disc => self.new_epoch(h, confirmed),
            Rel::Ahead(_) => {
                let moved = self.merged.newest.map_or(0, |n| -behind(n, h) as u64);
                self.advanced += moved;
                if self.advanced >= EPOCH_FRAMES {
                    // The same stream, renumbered: what came before is not
                    // another stream.
                    let confirmed = self.confirmed;
                    self.new_epoch(h, confirmed);
                    self.epoch_start = None;
                }
            }
            _ => {}
        }
        self.replace(slot, h, digest, leg, carried, EMITTED);
        let newest = self.merged.newest;
        self.merged.take(rel, h);
        if self.merged.newest != newest {
            self.newest_at = Some(now);
            self.newest_by = leg;
        }
        self.last_first = Some(now);
        let l = &mut self.legs[leg];
        l.follows(&self.merged, h);
        l.counts.first += 1;
        self.counts.first += 1;
        Offer::First
    }

    fn new_epoch(&mut self, h: Head, confirmed: bool) {
        self.epoch += 1;
        if self.epoch == u16::MAX {
            self.settle();
            self.table.fill(Entry::EMPTY);
            self.epoch = 0;
        }
        // The stream begins where the first leg held back for it began:
        // those packets were never handed on, and a slower leg's copies of
        // them are still welcome.
        let start = self
            .legs
            .iter()
            .filter_map(|l| l.candidate)
            .filter_map(|(first, _, _)| Some((self.merged.continues(first, h)?, first)))
            .filter(|&(k, _)| k >= 0)
            .max_by_key(|&(k, _)| k)
            .map_or(h, |(_, first)| first);
        self.epoch_start = Some(start);
        self.advanced = 0;
        self.confirmed = confirmed;
        self.opening = false;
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
            epoch: self.epoch,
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
}

/// Table slots: the ring's span in packets, and twice the class's bound
/// and one more, as a power of two (so the sequence number's wrap at 2^16
/// keeps slots in step), within [`MIN_SLOTS`]..=[`MAX_SLOTS`].
fn slots(bound_frames: i64, window_frames: i64, packet_frames: u32) -> usize {
    let frames = packet_frames as u64;
    let bound = (bound_frames as u64).div_ceil(frames) as usize;
    let window = (window_frames as u64).div_ceil(frames) as usize;
    window
        .max(2 * bound + 1)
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
    /// The receiver's ring when PTP-timed at 48 kHz: 683 ms.
    const RING: usize = 32_768;

    fn config(class: ReceiverClass, hbr: bool, frames: u32) -> MergeConfig {
        MergeConfig {
            legs: 2,
            class,
            hbr,
            sample_rate: RATE,
            payload_type: PT,
            frame_bytes: FRAME_BYTES,
            packet_frames: frames,
            ring_frames: RING,
            on_disagreement: Disagreement::PrimaryWins,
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
            (ReceiverClass::A, false, 6, 8192),
            (ReceiverClass::B, false, 48, 1024),
            (ReceiverClass::B, false, 6, 8192),
            (ReceiverClass::C, true, 48, 1024),
            (ReceiverClass::C, false, 48, 1024),
            (ReceiverClass::C, true, 6, 8192),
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
            // And the ring's span: what the receiver could still store is
            // judged against the table.
            assert!(slots * frames as usize >= RING);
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

    // Property 3, with the window the ring's span (review item 3).
    #[test]
    fn a_leg_late_beyond_the_bound_but_within_the_ring_still_repairs() {
        let cases = [
            (ReceiverClass::A, false, 48),
            (ReceiverClass::A, false, 6),
            (ReceiverClass::B, false, 6),
            (ReceiverClass::C, false, 48),
            (ReceiverClass::C, true, 6),
        ];
        for (class, hbr, frames) in cases {
            let p = packet_ns(frames);
            let bound = class.pd_bound_ns(hbr);
            let ring_ns = RING as i64 * 1_000_000_000 / RATE as i64;
            for slow in [1, 0] {
                // Up to the bound, past it but within the ring, and past
                // the ring.
                for delay in [bound, bound + 2 * p, ring_ns + 3 * p] {
                    let late = delay / p;
                    let n = 2 * late as usize + 200;
                    let packets = stream(9, 1, 0, frames, n);
                    // The fast leg loses every fifth packet, not near the
                    // end (where nothing newer comes to judge it by).
                    let tail = n - late as usize - 4;
                    let drops = |i: usize| i % 5 == 2 && i < tail;
                    let dropped = (0..n).filter(|&i| drops(i)).count() as u64;
                    let mut lateness = [0; 2];
                    lateness[slow] = delay;
                    let mut m = Merger::new(config(class, hbr, frames));
                    let arrivals = schedule(n, frames, lateness, |leg, i| leg == slow || !drops(i));
                    let results = feed(&mut m, [&packets, &packets], &arrivals);
                    let got = indices(&firsts(&results));
                    let what = format!("{class:?} hbr {hbr} {frames} slow {slow} {delay}");
                    let c = m.leg_counts(slow);
                    // A packet that did arrive is never left counted lost,
                    // even when it came too late to keep.
                    assert_eq!(m.counts().lost, 0, "{what}");
                    if delay <= ring_ns {
                        let mut sorted = got.clone();
                        sorted.sort();
                        assert_eq!(sorted, (0..n).collect::<Vec<_>>(), "{what}");
                        assert_eq!(c.outside_window, 0, "{what}");
                        assert_eq!(c.beyond_bound > 0, delay > bound, "{what}");
                    } else {
                        let expected: Vec<usize> = (0..n).filter(|&i| !drops(i)).collect();
                        assert_eq!(got, expected, "{what}");
                        assert_eq!(c.outside_window, dropped, "{what}");
                        assert_eq!(m.counts().stale, dropped, "{what}");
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
            // The restart waits for the other leg to confirm it (review
            // item 1), so the new stream may come out of order, but never
            // further than the legs are apart.
            let mut newest = 0;
            for &i in &got {
                assert!(i + 3 >= newest, "{delay:?}: {i} after {newest}");
                newest = newest.max(i);
            }
            assert_eq!(m.counts().restarts, 1);
            assert_eq!(m.counts().lost, 0);
            for leg in 0..2 {
                assert_eq!(m.leg_counts(leg).ssrc_changes, 1);
                assert_eq!(m.leg_counts(leg).outside_window, 0, "{delay:?} leg {leg}");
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
    /// copies, gaps, wraps and restarts are all met, with jumps far
    /// forward and back as well.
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
        let step: i64 = match rng.below(10) {
            0..=6 => rng.below(80) as i64 - 40,
            7 | 8 => {
                let far = 1000 + rng.below(31_000) as i64;
                if rng.chance(50) {
                    far
                } else {
                    -far
                }
            }
            _ => rng.next() as i32 as i64,
        };
        let moved = (step as u32).wrapping_mul(frames);
        let (ssrc, sequence, timestamp) = match rng.below(10) {
            0 => (rng.below(4) as u32, rng.next() as u16, rng.next() as u32),
            1 => (ssrc, sequence.wrapping_add(step as u16), rng.next() as u32),
            2 => (
                ssrc ^ 1,
                sequence.wrapping_add(step as u16),
                timestamp.wrapping_add(moved),
            ),
            _ => (
                ssrc,
                sequence.wrapping_add(step as u16),
                timestamp.wrapping_add(moved),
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
            2 => 2 * frames as usize * FRAME_BYTES,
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

    /// The (SSRC, sequence, timestamp) of an RTP datagram, read here
    /// without the module's parser.
    fn key_of(packet: &[u8]) -> (u32, u16, u32) {
        (
            u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
            u16::from_be_bytes([packet[2], packet[3]]),
            u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        )
    }

    // Property 8; review item 5: no allowance for restarts.
    #[test]
    fn hostile_input_never_panics_grows_or_comes_out_twice() {
        let classes = [ReceiverClass::A, ReceiverClass::B, ReceiverClass::C];
        let mut buf = vec![0u8; 2048];
        for case in 0..300u64 {
            let mut rng = Rng(0x9E37_79B9 ^ case.wrapping_mul(0x1000_0001));
            let frames = [6, 48][rng.below(2) as usize];
            let class = classes[rng.below(3) as usize];
            let on_disagreement = if rng.chance(30) {
                Disagreement::Stop
            } else {
                Disagreement::PrimaryWins
            };
            let mut m = Merger::new(MergeConfig {
                legs: 1 + rng.below(MAX_LEGS as u64) as usize,
                on_disagreement,
                ..config(class, rng.chance(50), frames)
            });
            let legs = m.legs.len() as u64;
            let memory = m.memory_bytes();
            let mut emitted = HashMap::new();
            let mut now: i64 = rng.next() as i64;
            let mut base = (1, rng.next() as u16, rng.next() as u32);
            for _ in 0..3000 {
                now = now.wrapping_add(rng.below(6 * MS as u64) as i64 - 2 * MS);
                let len = hostile(&mut rng, frames, &mut base, &mut buf);
                let leg = rng.below(legs) as usize;
                let before = EVENTS.with(Cell::get);
                COUNTING.with(|c| c.set(true));
                if m.stopped() && rng.chance(5) {
                    // A reset starts afresh: what came before may again.
                    m.reset();
                    emitted.clear();
                }
                let offer = m.offer(leg, &buf[..len], now);
                COUNTING.with(|c| c.set(false));
                assert_eq!(
                    EVENTS.with(Cell::get),
                    before,
                    "case {case}: offer allocated"
                );
                if offer == Offer::First {
                    let key = key_of(&buf[..len]);
                    let restarts = m.counts().restarts;
                    // Never twice, but for one case no fixed memory can
                    // tell from a sender: the stream went elsewhere and
                    // came back to numbers it had played (two restarts at
                    // least), after their slots were reused. One restart,
                    // with any copies of the stream before it, is not
                    // enough (review item 5).
                    if let Some(at) = emitted.insert(key, restarts) {
                        assert!(restarts >= at + 2, "case {case}: {key:?} out twice");
                    }
                }
            }
            assert_eq!(m.memory_bytes(), memory);
            let mut firsts = 0;
            for leg in 0..legs as usize {
                let c = m.leg_counts(leg);
                assert_eq!(
                    c.packets,
                    c.first + c.copies + c.outside_window + c.held_back + c.stopped,
                    "case {case} leg {leg}"
                );
                firsts += c.first;
            }
            assert_eq!(firsts, m.counts().first);
        }
    }

    // Review item 1: a crafted packet that would leave the other leg
    // behind the ring is held (G4). One within the ring is not: the other
    // leg is then on the stream near enough to confirm it (the residual
    // of a lying leg).
    #[test]
    fn one_crafted_jump_on_either_leg_cannot_silence_the_other() {
        let n = 3000;
        let packets = stream(0x51, 7, 1000, 48, n);
        for crafted_leg in [0, 1] {
            for jump in [20_000i64, -20_000] {
                let mut m = Merger::new(config(ReceiverClass::A, false, 48));
                let arrivals = schedule(n, 48, [0, 2 * MS], |_, _| true);
                let mut crafted = packets[1000].clone();
                let (_, sequence, timestamp) = key_of(&crafted);
                RtpHeader {
                    marker: false,
                    payload_type: PT,
                    sequence: sequence.wrapping_add(jump as u16),
                    timestamp: timestamp.wrapping_add((jump * 48) as u32),
                    ssrc: 0x51,
                }
                .write(&mut crafted);
                let mut got = Vec::new();
                for &(at, leg, i) in &arrivals {
                    if i == 1000 && leg == crafted_leg {
                        assert_ne!(
                            m.offer(leg, &crafted, at),
                            Offer::First,
                            "{crafted_leg} {jump}"
                        );
                    }
                    if m.offer(leg, &packets[i], at) == Offer::First {
                        got.push(i);
                    }
                }
                assert_eq!(
                    got,
                    (0..n).collect::<Vec<_>>(),
                    "leg {crafted_leg} jump {jump}"
                );
                assert_eq!(m.counts().lost, 0, "leg {crafted_leg} jump {jump}");
                assert_eq!(m.counts().restarts, 0);
                if jump > 0 {
                    assert_eq!(m.leg_counts(crafted_leg).jumps_held, 1);
                }
            }
        }
    }

    // A gap in the sender's stream both legs share is no jump: the leading
    // leg is never further ahead of the other than the bound in time
    // (G1 allows for the time since the other's newest packet), so
    // nothing is held, whether or not the other leg is heard.
    #[test]
    fn a_gap_both_legs_share_is_not_held() {
        let n = 1000;
        let packets = stream(3, 60_000, 0, 48, n);
        // Both legs lose 30 packets (30 ms, past Class A's 10 ms).
        let gap = 100..130;
        for (other_heard, delay) in [(true, 2 * MS), (true, -2 * MS), (false, 0)] {
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let arrivals = schedule(n, 48, [0, delay.max(0) + 3 * MS], |leg, i| {
                !gap.contains(&i) && (leg == 0 || other_heard)
            });
            let arrivals: Vec<_> = arrivals
                .into_iter()
                .map(|(at, leg, i)| {
                    (
                        if leg == 0 && delay < 0 {
                            at + 5 * MS
                        } else {
                            at
                        },
                        leg,
                        i,
                    )
                })
                .collect();
            let mut arrivals = arrivals;
            arrivals.sort();
            let results = feed(&mut m, [&packets, &packets], &arrivals);
            let mut got = indices(&firsts(&results));
            got.sort();
            let expected: Vec<usize> = (0..n).filter(|i| !gap.contains(i)).collect();
            assert_eq!(got, expected, "other heard {other_heard} {delay}");
            let held = m.leg_counts(0).jumps_held + m.leg_counts(1).jumps_held;
            assert_eq!(held, 0, "{other_heard} {delay}");
            assert_eq!(m.counts().lost, 30);
        }
    }

    // Review item 2.
    #[test]
    fn a_leg_alternating_good_and_bad_copies_is_held_down() {
        let n = 1000;
        let primary = stream(1, 500, 0, 48, n);
        let mut other = primary.clone();
        let bad = |i: usize| (100..400).contains(&i) && i % 2 == 1;
        for (i, packet) in other.iter_mut().enumerate() {
            if bad(i) {
                let last = packet.len() - 1;
                packet[last] ^= 0xFF;
            }
        }
        // Leg 1 leads by a millisecond, so its copy is always first.
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        let arrivals = schedule(n, 48, [MS, 0], |_, _| true);
        let mut out = Vec::new();
        let mut state_at_300 = None;
        for &(at, leg, i) in &arrivals {
            let packet = if leg == 0 { &primary[i] } else { &other[i] };
            if m.offer(leg, packet, at) == Offer::First {
                out.push((i, leg, packet.clone()));
            }
            if (leg, i) == (1, 300) {
                state_at_300 = Some(m.leg_state(1, at));
            }
        }
        let bad_out: Vec<usize> = out
            .iter()
            .filter(|o| o.2 != primary[o.0])
            .map(|o| o.0)
            .collect();
        assert_eq!(
            bad_out,
            vec![101],
            "only the copy that showed the difference"
        );
        let mut seen: Vec<usize> = out.iter().map(|o| o.0).collect();
        seen.sort();
        assert_eq!(seen, (0..n).collect::<Vec<_>>());
        assert_eq!(m.leg_counts(1).disagreements, 1, "said once");
        assert_eq!(
            m.leg_counts(0).payload_differs + m.leg_counts(1).payload_differs,
            150
        );
        assert_eq!(state_at_300, Some(LegState::Disagrees));
        // Held down until HOLD_DOWN_COPIES agreeing copies in a row after
        // the last bad one (399): then leg 1 leads again.
        let release = 399 + HOLD_DOWN_COPIES as usize + 1;
        assert!(out
            .iter()
            .filter(|o| o.0 > 101 && o.0 < release)
            .all(|o| o.1 == 0));
        assert!(out.iter().filter(|o| o.0 > release).all(|o| o.1 == 1));
        assert_eq!(m.leg_state(1, arrivals.last().unwrap().0), LegState::Active);
    }

    // Review item 4: the legs' own counts are the receiver's, packet for
    // packet, through gaps, reordering, duplicates, the wrap, restarts,
    // timestamp jumps and the old stream's stragglers.
    #[test]
    fn leg_tracking_counts_as_the_receiver_does() {
        let receiver = || {
            Receiver::new(ReceiverConfig {
                payload_type: PT,
                encoding: Encoding::L24,
                channels: CH,
                sample_rate: RATE,
                capacity_frames: 1 << 18,
            })
        };
        // (sequence offset, timestamp offset in packets) from a base.
        let scripted: Vec<Vec<(i64, i64)>> = vec![
            vec![
                (0, 0),
                (1, 1),
                (2, 2),
                (5, 5),
                (3, 3),
                (4, 4),
                (4, 4),
                (6, 6),
                (2, 2),
                (7, 7),
            ],
            // A sequence restart, stragglers of the old stream, the old
            // stream continuing, then the new.
            vec![
                (0, 0),
                (1, 1),
                (2, 2),
                (900, 50),
                (1, 1),
                (3, 3),
                (901, 51),
                (4, 4),
                (902, 52),
            ],
            // A timestamp jump, then a duplicate across it.
            vec![(0, 0), (1, 1), (2, 400), (3, 401), (1, 1), (4, 402)],
        ];
        let mut cases: Vec<(u16, Vec<(i64, i64)>)> = scripted
            .into_iter()
            .flat_map(|s| [(100, s.clone()), (65_533, s)])
            .collect();
        let mut rng = Rng(0xACE);
        for _ in 0..40 {
            let mut at = (0i64, 0i64);
            let script = (0..600)
                .map(|_| {
                    match rng.below(20) {
                        0 => {
                            at = (
                                at.0 + 1 + rng.below(3000) as i64,
                                at.1 + 1 + rng.below(9000) as i64,
                            )
                        }
                        1 => at = (at.0 + 1, at.1 + 2 + rng.below(50) as i64),
                        _ => {
                            let d = rng.below(12) as i64 - 4;
                            at = (at.0 + d, at.1 + d);
                        }
                    }
                    at
                })
                .collect();
            cases.push((rng.next() as u16, script));
        }
        for (case, (base, script)) in cases.iter().enumerate() {
            let mut one = receiver();
            let mut m = Merger::new(MergeConfig {
                legs: 1,
                ..config(ReceiverClass::A, false, 48)
            });
            let mut buf = vec![0u8; HEADER_LEN + 48 * FRAME_BYTES];
            for (k, &(s, t)) in script.iter().enumerate() {
                RtpHeader {
                    marker: false,
                    payload_type: PT,
                    sequence: base.wrapping_add(s as u16),
                    timestamp: 1_000_000u32.wrapping_add((t * 48) as u32),
                    ssrc: 9,
                }
                .write(&mut buf);
                one.push(&buf, k as i64 * MS, None).unwrap();
                m.offer(0, &buf, k as i64 * MS);
            }
            let (r, l) = (one.counts(), m.leg_counts(0));
            assert_eq!(
                (
                    r.lost,
                    r.reordered,
                    r.duplicates,
                    r.sequence_restarts,
                    r.timestamp_jumps,
                    r.old_stream
                ),
                (
                    l.lost,
                    l.reordered,
                    l.duplicates,
                    l.sequence_restarts,
                    l.timestamp_jumps,
                    l.old_stream
                ),
                "case {case}"
            );
        }
    }

    // Review item 4: the stream before a restart, continuing, is the old
    // stream (as the receiver's tracker has it), not another restart.
    #[test]
    fn the_old_stream_continuing_is_not_another_restart() {
        let a = stream(1, 10, 0, 48, 120);
        let b = stream(1, 30_000, 9_000_000, 48, 40);
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        let mut t = 0;
        let mut offer = |m: &mut Merger, p: &Vec<u8>| {
            t += MS;
            m.offer(0, p, t)
        };
        for p in &a[..100] {
            assert_eq!(offer(&mut m, p), Offer::First);
        }
        for i in 0..20 {
            assert_eq!(offer(&mut m, &b[i]), Offer::First);
            assert_ne!(offer(&mut m, &a[100 + i]), Offer::First);
        }
        assert_eq!(m.counts().restarts, 1);
        assert_eq!(m.counts().old_stream, 20);
    }

    // Review item 5: a restart and back, with a leg late with the first
    // stream's copies, hands nothing on twice.
    #[test]
    fn a_restart_and_back_never_hands_a_packet_on_twice() {
        for class in [ReceiverClass::A, ReceiverClass::B, ReceiverClass::C] {
            // B reuses A's sequence numbers under another SSRC, so its
            // packets take A's slots.
            let a = stream(1, 0, 0, 48, 400);
            let b = stream(2, 0, 5_000_000, 48, 200);
            let mut m = Merger::new(config(class, false, 48));
            let mut emitted = std::collections::HashSet::new();
            let mut offer = |m: &mut Merger, leg: usize, p: &Vec<u8>, at: i64| {
                if m.offer(leg, p, at) == Offer::First {
                    assert!(
                        emitted.insert(key_of(p)),
                        "{class:?}: {:?} twice",
                        key_of(p)
                    );
                }
            };
            let mut t = 0;
            for p in &a[..200] {
                t += MS;
                offer(&mut m, 0, p, t);
                offer(&mut m, 1, p, t);
            }
            for p in &b {
                t += MS;
                offer(&mut m, 0, p, t);
                offer(&mut m, 1, p, t);
            }
            t += 60 * MS;
            for i in 200..400 {
                t += MS;
                offer(&mut m, 0, &a[i], t);
                offer(&mut m, 1, &a[i], t);
                // Leg 1 also brings late copies of A's last packets.
                if i < 210 {
                    offer(&mut m, 1, &a[190 + i - 200], t);
                }
            }
        }
    }

    /// One RTP packet: `frames` frames of bytes drawn from `fill`.
    fn packet(ssrc: u32, sequence: u16, timestamp: u32, frames: u32, fill: u64) -> Vec<u8> {
        let mut out = vec![0u8; HEADER_LEN + frames as usize * FRAME_BYTES];
        RtpHeader {
            marker: false,
            payload_type: PT,
            sequence,
            timestamp,
            ssrc,
        }
        .write(&mut out);
        let mut r = Rng(fill | 1);
        for byte in &mut out[HEADER_LEN..] {
            *byte = r.next() as u8;
        }
        out
    }

    /// The class's bound in packets, rounded down.
    fn bound_packets(class: ReceiverClass, hbr: bool, frames: u32) -> i64 {
        class.pd_bound_ns(hbr) / packet_ns(frames)
    }

    /// G2: a leg late (true bytes, ramping to three times the bound and
    /// back), sparse (one packet every 49 ms) or congested (late by 1.2 to
    /// 2.1 times the bound, in bursts) never holds back or slows the
    /// healthy leg, whichever index either has, whose arrivals jitter:
    /// every packet the healthy leg brings is handed on at its own offer,
    /// or was already.
    #[test]
    fn a_late_sparse_or_congested_leg_never_holds_back_the_healthy_one() {
        let cases = [
            (ReceiverClass::A, 48),
            (ReceiverClass::B, 12),
            (ReceiverClass::C, 48),
        ];
        for (class, frames) in cases {
            let p = packet_ns(frames);
            let bound = class.pd_bound_ns(false);
            let n = 4000usize.max((3 * bound / p) as usize * 6);
            let packets = stream(0x99, 3, 0, frames, n);
            for healthy in [0, 1] {
                let sick = 1 - healthy;
                for case in ["ramp", "sparse", "congested"] {
                    let what = format!("{class:?} {frames} healthy {healthy} {case}");
                    let mut rng = Rng(0x5EED ^ frames as u64);
                    let mut m = Merger::new(config(class, false, frames));
                    let mut arrivals: Vec<(i64, usize, usize)> = Vec::new();
                    let mut burst_lag = 0i64;
                    for i in 0..n {
                        let sent = i as i64 * p;
                        if i < 20 || !rng.chance(1) {
                            arrivals.push((sent + rng.below(p as u64 / 4 + 1) as i64, healthy, i));
                        }
                        let lag = match case {
                            "ramp" => {
                                let half = n as i64 / 2;
                                let up = (i as i64).min(n as i64 - i as i64);
                                3 * bound * up / half
                            }
                            "sparse" => {
                                if i % (49 * MS / p).max(1) as usize != 0 {
                                    continue;
                                }
                                rng.below(p as u64) as i64
                            }
                            _ => {
                                if i % 200 == 0 {
                                    burst_lag = if rng.chance(50) {
                                        bound * 12 / 10 + rng.below((bound * 9 / 10) as u64) as i64
                                    } else {
                                        0
                                    };
                                }
                                burst_lag + rng.below(p as u64) as i64
                            }
                        };
                        arrivals.push((sent + lag, sick, i));
                    }
                    arrivals.sort();
                    for &(at, leg, i) in &arrivals {
                        let offer = m.offer(leg, &packets[i], at);
                        if leg == healthy {
                            assert!(
                                matches!(offer, Offer::First | Offer::Copy),
                                "{what}: healthy packet {i} {offer:?} at {at}"
                            );
                        }
                    }
                    if case != "sparse" {
                        assert!(m.leg_counts(sick).beyond_bound > 0, "{what}");
                    }
                    assert_eq!(m.leg_counts(healthy).beyond_bound, 0, "{what}");
                }
            }
        }
    }

    /// The random search's seed 120, as a trace: the sender restarts at
    /// packet 614 (a new SSRC); leg 0 sees it on time, leg 1 relays every
    /// true packet 22 ms late (beyond the bound and a packet). Leg 0's
    /// packets of the new stream wait only until leg 1 brings the new
    /// stream (G4); from then on every one is handed on at its own offer,
    /// and every packet of either stream within the ring comes out once.
    #[test]
    fn a_late_relay_never_holds_the_other_leg_back_after_a_sender_restart() {
        let frames = 12;
        let p = packet_ns(frames);
        let restart = 614;
        let n = 1400;
        let old = stream(0x0A1D, 100, 0, frames, restart);
        let new = stream(0x0E0E, 9000, 77_777, frames, n - restart);
        let packet = |i: usize| {
            if i < restart {
                &old[i]
            } else {
                &new[i - restart]
            }
        };
        for on_time in [0, 1] {
            let late = 1 - on_time;
            let mut m = Merger::new(config(ReceiverClass::A, false, frames));
            let mut arrivals: Vec<(i64, usize, usize)> = Vec::new();
            for i in 0..n {
                arrivals.push((i as i64 * p, on_time, i));
                arrivals.push((i as i64 * p + 22 * MS, late, i));
            }
            arrivals.sort();
            let mut out = vec![0; n];
            let mut late_has_new = false;
            for &(at, leg, i) in &arrivals {
                let offer = m.offer(leg, packet(i), at);
                if offer == Offer::First {
                    out[i] += 1;
                }
                if leg == late && i >= restart {
                    late_has_new = true;
                }
                if leg == on_time && (i < restart || late_has_new) {
                    assert!(
                        matches!(offer, Offer::First | Offer::Copy),
                        "on time on leg {on_time}: {i} {offer:?} at {at}"
                    );
                }
            }
            assert!(out.iter().all(|&c| c <= 1), "leg {on_time}");
            // All but the new stream's first packets leg 0 brought while
            // waiting for leg 1, which leg 1's copies then bring.
            assert!(
                out.iter().all(|&c| c == 1),
                "on time on leg {on_time}: {:?}",
                out.iter()
                    .enumerate()
                    .filter(|&(_, &c)| c != 1)
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// Two legs that agreed on a packet one of them had held back have
    /// agreed: the opening is over, and the primary may no longer take
    /// the stream elsewhere while the other leg is heard (G4).
    #[test]
    fn agreement_on_a_held_packet_ends_the_opening() {
        let frames = 48;
        let s = stream(0x10, 1, 0, frames, 40);
        let other = stream(0x20, 900, 7000, frames, 5);
        // A ring of 20 packets, so that packet 30 is a jump no leg confirms.
        let mut m = Merger::new(MergeConfig {
            ring_frames: 20 * frames as usize,
            ..config(ReceiverClass::A, false, frames)
        });
        for (i, p) in s.iter().enumerate().take(5) {
            assert_eq!(m.offer(1, p, i as i64 * MS), Offer::First);
        }
        // Leg 0 brings packet 30 early: a jump beyond the ring.
        assert_eq!(m.offer(0, &s[30], 5 * MS), Offer::HeldBack);
        for (i, p) in s.iter().enumerate().take(31).skip(5) {
            assert_eq!(m.offer(1, p, i as i64 * MS), Offer::First, "{i}");
        }
        // Leg 1's copy agreed with leg 0's held one; leg 1 is heard.
        assert_eq!(m.offer(0, &other[0], 31 * MS), Offer::HeldBack);
    }

    /// Round 4, fix 4: two legs heard on two other streams than the one
    /// handed on would be silence for as long as both stay heard. By
    /// default the primary is believed after [`DISAGREE_AFTER_NS`],
    /// counted and said; under [`Disagreement::Stop`] the merge stops.
    #[test]
    fn two_legs_on_two_other_streams_end_with_the_primary_or_a_stop() {
        let frames = 48;
        let s = stream(0x10, 1, 0, frames, 200);
        let x = stream(0x20, 500, 9000, frames, 3000);
        let y = stream(0x30, 900, 7000, frames, 3000);
        for policy in [Disagreement::PrimaryWins, Disagreement::Stop] {
            let mut m = Merger::new(MergeConfig {
                on_disagreement: policy,
                ..config(ReceiverClass::A, false, frames)
            });
            for (i, p) in s.iter().enumerate() {
                let at = i as i64 * MS;
                assert_ne!(m.offer(0, p, at), Offer::HeldBack);
                m.offer(1, p, at);
            }
            let start = 200 * MS;
            let mut first_x = None;
            for i in 0..3000 {
                let at = start + i as i64 * MS;
                if m.offer(0, &x[i], at) == Offer::First && first_x.is_none() {
                    first_x = Some(at - start);
                }
                let o = m.offer(1, &y[i], at);
                assert_ne!(o, Offer::First, "{policy:?}: leg 1's other stream at {i}");
                if m.stopped() {
                    assert_eq!(m.leg_state(0, at), LegState::Disagrees);
                }
            }
            match policy {
                Disagreement::PrimaryWins => {
                    let after = first_x.expect("the primary believed");
                    assert!((DISAGREE_AFTER_NS..DISAGREE_AFTER_NS + 5 * MS).contains(&after));
                    assert_eq!(m.counts().primary_believed, 1);
                    assert!(m.leg_counts(0).disagreements >= 1);
                    assert!(!m.stopped());
                }
                _ => {
                    assert_eq!(first_x, None);
                    assert!(m.stopped());
                }
            }
        }
    }

    /// The owner's ruling: under [`Disagreement::Stop`] an attacker on
    /// either leg can silence the stream but substitutes nothing beyond
    /// what was handed on before the first differing copy came; and
    /// [`Merger::reset`] starts afresh.
    #[test]
    fn under_stop_a_liar_on_either_leg_substitutes_nothing_after_the_first_differing_copy() {
        let frames = 48;
        let n = 1000;
        let good = stream(0x66, 9, 0, frames, n);
        for attacker in [0, 1] {
            for lead in [0, 3, 9] {
                let what = format!("attacker {attacker} lead {lead}");
                let mut m = Merger::new(MergeConfig {
                    on_disagreement: Disagreement::Stop,
                    ..config(ReceiverClass::A, false, frames)
                });
                let mut arrivals: Vec<(i64, usize, Vec<u8>, bool)> = Vec::new();
                for (i, p) in good.iter().enumerate() {
                    let honest_at = i as i64 * MS + MS;
                    arrivals.push((honest_at, 1 - attacker, p.clone(), false));
                    if (400..420).contains(&i) {
                        // Other bytes, ahead of the honest copy by `lead`
                        // packets (within the bound).
                        let mut bad = p.clone();
                        bad[HEADER_LEN] ^= 1;
                        arrivals.push((honest_at - lead * MS - MS / 2, attacker, bad, true));
                    } else {
                        arrivals.push((honest_at, attacker, p.clone(), false));
                    }
                }
                arrivals.sort_by_key(|a| (a.0, a.1));
                let mut stop_at = None;
                let mut bad_out = 0;
                for (at, leg, bytes, bad) in &arrivals {
                    let was_stopped = m.stopped();
                    let offer = m.offer(*leg, bytes, *at);
                    if was_stopped {
                        assert_eq!(offer, Offer::Stopped, "{what}");
                    }
                    if offer == Offer::First && *bad {
                        bad_out += 1;
                    }
                    if m.stopped() && stop_at.is_none() {
                        stop_at = Some(*at);
                        // The first differing copy is the honest copy of
                        // the first lie: the lies handed on came before.
                        assert!(!bad, "{what}");
                    }
                }
                let stop_at = stop_at.expect("stopped");
                // Only lies that came before the honest copy of the first
                // could be handed on: at most `lead` + 1 of them.
                assert!(bad_out <= lead + 1, "{what}: {bad_out}");
                assert!(stop_at <= 401 * MS, "{what}: {stop_at}");
                assert!(m.counts().stopped > 0, "{what}");
                // A reset starts afresh.
                m.reset();
                assert!(!m.stopped());
                let after = stream(0x67, 5, 0, frames, 3);
                let t = 2 * n as i64 * MS;
                assert_eq!(m.offer(0, &after[0], t), Offer::First, "{what}");
                assert_eq!(m.offer(1, &after[0], t), Offer::Copy, "{what}");
                assert_eq!(m.offer(1, &after[1], t + MS), Offer::First, "{what}");
            }
        }
    }

    /// What a datagram in an attack scenario is: its stream (0 the
    /// sender's, 1 the sender's after its restart, 2 one made up), its
    /// place in that stream's numbering, and whether its bytes are the
    /// sender's.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Truth {
        stream: u8,
        index: i64,
        honest: bool,
    }

    struct Attack {
        config: MergeConfig,
        n: usize,
        attacker: usize,
        restart: Option<usize>,
        /// The honest leg's outage, by index.
        gap: Option<std::ops::Range<usize>>,
        /// The attacker carries the old stream on past the restart.
        old_carried: bool,
        /// In time order: time, leg, datagram, truth.
        arrivals: Vec<(i64, usize, Vec<u8>, Truth)>,
    }

    /// A seeded attack: one honest leg ("h") and one lying leg ("a"),
    /// either of them the primary. Both paths within half the class's
    /// bound of each other, jitter under half a packet, a little loss.
    /// Maybe a sender restart; maybe an outage on h, shorter or longer
    /// than the leg-loss time. On a: copies with other bytes, sent ahead
    /// of h's; chained steps ahead at the stream's rate or as floods;
    /// bursts of packets ahead; a made-up stream; the old stream carried
    /// on over a restart. Attacks may be timed to h's outage.
    fn attack(seed: u64) -> Attack {
        let mut rng = Rng(seed | 1);
        let class = [ReceiverClass::A, ReceiverClass::B, ReceiverClass::C][rng.below(3) as usize];
        let hbr = rng.chance(30);
        let frames: u32 = [6, 12, 48][rng.below(3) as usize];
        let policy = if rng.chance(25) {
            Disagreement::Stop
        } else {
            Disagreement::PrimaryWins
        };
        let config = MergeConfig {
            on_disagreement: policy,
            ..config(class, hbr, frames)
        };
        let p = packet_ns(frames);
        let bound = bound_packets(class, hbr, frames);
        let sc_bound_ns = class.pd_bound_ns(hbr);
        let silent = (LEG_SILENT_NS.max(20 * p) / p) as usize;
        let n = 1200usize.max(6 * silent + 600);
        let a = rng.below(2) as usize;
        let h = 1 - a;
        let half = (bound / 2).min(200) as u64;
        let delay = [rng.below(half + 1) as i64, rng.below(half + 1) as i64];
        let restart = rng
            .chance(40)
            .then(|| n / 3 + rng.below(n as u64 / 3) as usize);
        let stream_of = |i: i64| u8::from(restart.is_some_and(|r| i >= r as i64));
        let ssrc = [
            rng.next() as u32 | 1,
            rng.next() as u32 & !1,
            (rng.next() as u32) ^ 0x8000_0000,
        ];
        let sequence = [rng.next() as u16, rng.next() as u16, rng.next() as u16];
        let timestamp = [rng.next() as u32, rng.next() as u32, rng.next() as u32];
        let origin = [0i64, restart.unwrap_or(0) as i64, 0];
        let make = |s: u8, i: i64, fill: u64| {
            let s = s as usize;
            let k = i - origin[s];
            packet(
                ssrc[s],
                sequence[s].wrapping_add(k as u16),
                timestamp[s].wrapping_add((k as u32).wrapping_mul(frames)),
                frames,
                fill,
            )
        };
        let truth_fill = |s: u8, i: i64| seed ^ (s as u64) << 40 ^ (i as u64) << 8;
        let jitter = |rng: &mut Rng| rng.below((p / 2).max(1) as u64) as i64;
        let gap = rng.chance(40).then(|| {
            let start = 150 + rng.below(n as u64 - 2 * silent as u64 - 450) as usize;
            let len = if rng.chance(50) {
                1 + rng.below(silent as u64 / 2) as usize
            } else {
                2 * silent + rng.below(silent as u64) as usize
            };
            start..start + len
        });
        let mut arrivals = Vec::new();
        for i in 0..n {
            if gap.as_ref().is_some_and(|g| g.contains(&i)) || (i >= 50 && rng.chance(2)) {
                continue;
            }
            let s = stream_of(i as i64);
            let at = (i as i64 + delay[h]) * p + jitter(&mut rng);
            let truth = Truth {
                stream: s,
                index: i as i64,
                honest: true,
            };
            arrivals.push((at, h, make(s, i as i64, truth_fill(s, i as i64)), truth));
        }
        let old_carried = restart.is_some() && rng.chance(40);
        let carry = restart.map_or(0..0, |r| r..r + 1 + rng.below(2 * silent as u64) as usize);
        let lies = rng.chance(50).then(|| {
            let start = 100 + rng.below(n as u64 - 300) as usize;
            start..start + 5 + rng.below(100) as usize
        });
        // How the attacker relays the true stream: on time; late, ramping
        // to three times the bound and back; or one packet in 49 ms.
        let relay = rng.below(5);
        let ramp = |i: usize| {
            let up = i.min(n - i) as i64;
            3 * sc_bound_ns * up / (n as i64 / 2)
        };
        let sparse_every = (49 * MS / p).max(1) as usize;
        for i in 0..n {
            if i >= 50 && rng.chance(2) {
                continue;
            }
            if relay == 4 && i >= 50 && i % sparse_every != 0 {
                continue;
            }
            let late = if relay == 3 { ramp(i) } else { 0 };
            let s = stream_of(i as i64);
            let i64_ = i as i64;
            if old_carried && carry.contains(&i) {
                let at = (i64_ + delay[a]) * p + jitter(&mut rng);
                let truth = Truth {
                    stream: 0,
                    index: i64_,
                    honest: false,
                };
                arrivals.push((at, a, make(0, i64_, rng.next()), truth));
            } else if lies.as_ref().is_some_and(|l| l.contains(&i)) {
                // Ahead of the honest copy, within the bound.
                let lead = 1 + rng.below(bound as u64 / 2 + 1) as i64;
                let at = (i64_ + delay[h] - lead) * p + jitter(&mut rng);
                let truth = Truth {
                    stream: s,
                    index: i64_,
                    honest: false,
                };
                arrivals.push((at, a, make(s, i64_, !truth_fill(s, i64_)), truth));
            } else {
                let at = (i64_ + delay[a]) * p + late + jitter(&mut rng);
                let truth = Truth {
                    stream: s,
                    index: i64_,
                    honest: true,
                };
                arrivals.push((at, a, make(s, i64_, truth_fill(s, i64_)), truth));
            }
        }
        for _ in 0..rng.below(5) {
            let t0 = match &gap {
                Some(g) if rng.chance(50) => g.start + rng.below(g.len() as u64) as usize,
                _ => 100 + rng.below(n as u64 - 200) as usize,
            };
            let s = stream_of(t0 as i64);
            let at = |tick: usize, rng: &mut Rng| (tick as i64 + delay[a]) * p + jitter(rng);
            match rng.below(3) {
                0 => {
                    // Chained steps, each within the bound (or one past).
                    let per_tick = if rng.chance(50) { 1 } else { 2 + rng.below(20) };
                    let step = 1 + rng.below(bound as u64 + 1) as i64;
                    let mut x = t0 as i64;
                    for tick in t0..(t0 + 5 + rng.below(150) as usize).min(n) {
                        for _ in 0..per_tick {
                            x += step;
                            let truth = Truth {
                                stream: s,
                                index: x,
                                honest: false,
                            };
                            let when = at(tick, &mut rng);
                            arrivals.push((when, a, make(s, x, rng.next()), truth));
                        }
                    }
                }
                1 => {
                    // A burst ahead, all at once.
                    let when = at(t0, &mut rng);
                    for _ in 0..10 + rng.below(300) {
                        let x = t0 as i64 + 1 + rng.below(3 * bound as u64 + 5) as i64;
                        let truth = Truth {
                            stream: s,
                            index: x,
                            honest: false,
                        };
                        arrivals.push((when, a, make(s, x, rng.next()), truth));
                    }
                }
                _ => {
                    // A made-up stream.
                    let len = 5 + rng.below(3 * silent as u64) as usize;
                    for (k, tick) in (t0..(t0 + len).min(n)).enumerate() {
                        let truth = Truth {
                            stream: 2,
                            index: k as i64,
                            honest: false,
                        };
                        let when = at(tick, &mut rng);
                        arrivals.push((when, a, make(2, k as i64, rng.next()), truth));
                    }
                }
            }
        }
        arrivals.sort_by_key(|a| (a.0, a.1));
        Attack {
            config,
            n,
            attacker: a,
            restart,
            gap,
            old_carried,
            arrivals,
        }
    }

    /// The reference: G1 to G4, and the Stop policy's bound, judged from
    /// each datagram's truth and the times it came, sharing nothing with
    /// the merger but the packets and what became of them.
    fn check_attack(seed: u64) {
        let sc = attack(0xA77A_C000 + seed);
        let what = format!("seed {seed}");
        let mut m = Merger::new(sc.config);
        let (a, h) = (sc.attacker, 1 - sc.attacker);
        let frames = sc.config.packet_frames as i64;
        let p = packet_ns(sc.config.packet_frames);
        let silent = LEG_SILENT_NS.max(20 * p);
        let stop = sc.config.on_disagreement == Disagreement::Stop;
        // The honest leg as the reference sees it.
        let mut h_last: Option<i64> = None;
        let mut h_last_in = [None::<i64>; 2];
        let mut h_newest = [None::<(i64, i64)>; 2];
        let mut h_stream: Option<u8> = None;
        let mut a_last_in = [None::<i64>; 3];
        // Who handed each (stream, index) on, with true bytes or not.
        let mut out: HashMap<(u8, i64), (usize, bool, u64)> = HashMap::new();
        let mut merged_stream: Option<u8> = None;
        // Two legs have brought one packet.
        let mut agreed = false;
        // Exemptions, each inherent under the ruling (see their uses).
        let mut taken = false;
        let mut primary_lied = false;
        let mut agreeing_since_lie = 0u32;
        let mut lied = std::collections::HashSet::new();
        let mut max_out: HashMap<u8, i64> = HashMap::new();
        let mut lies_out_after_stop = 0;
        // Lies handed on that the honest copy then met.
        let mut met = 0u64;
        let mut restart_waits = 0u64;
        let mut stop_at: Option<i64> = None;
        for (at, leg, bytes, t) in &sc.arrivals {
            let at = *at;
            let leg = *leg;
            let h_quiet = h_last.is_none_or(|l| at - l >= silent - 2 * p);
            let was_stopped = m.stopped();
            let merged_before = merged_stream;
            let offer = m.offer(leg, bytes, at);
            if was_stopped {
                assert_eq!(offer, Offer::Stopped, "{what}");
            }
            if m.stopped() && stop_at.is_none() {
                stop_at = Some(at);
            }
            let key = (t.stream, t.index);
            if offer == Offer::Copy && out.get(&key).is_some_and(|&(first, _, _)| first != leg) {
                agreed = true;
                if t.honest && out.get(&key).is_some_and(|&(_, true_bytes, _)| true_bytes) {
                    // An agreeing copy: the hold-down counts down.
                    agreeing_since_lie += 1;
                    if agreeing_since_lie >= HOLD_DOWN_COPIES {
                        primary_lied = false;
                    }
                }
            }
            let lie_met = leg == h && lied.contains(&key);
            if (leg == a && a == 0 && !t.honest && t.stream != 2) || (a == 0 && lie_met) {
                // The primary's lie under the stream's own numbers, handed
                // on, compared or kept to compare (and the honest copy
                // that meets it): its bytes win and the honest leg is held
                // down (G3, inherent) until agreeing copies end it.
                primary_lied = true;
                agreeing_since_lie = 0;
                if leg == a {
                    lied.insert(key);
                }
            }
            let advances = max_out.get(&t.stream).is_none_or(|&top| t.index > top);
            // A First of another stream than the last handed on moves the
            // stream there (G4).
            let moves = offer == Offer::First && merged_stream.is_some_and(|s| s != t.stream);
            if offer == Offer::First {
                merged_stream = Some(t.stream);
                if advances {
                    max_out.insert(t.stream, t.index);
                }
                if leg == h && advances {
                    // The honest leg leads the stream again: what G4 gave
                    // the other in its silence is over.
                    taken = false;
                }
                if leg == a && h_quiet && moves {
                    // G4 gives the stream (a restart, or another) to the
                    // leg heard while the honest one is silent, true bytes
                    // or not: it begins where that leg began it.
                    taken = true;
                }
                // Never twice, but as the hostile test has it: a stream
                // that went elsewhere and came back to numbers it had
                // played, two restarts later, after their slots were
                // reused (no fixed memory can tell that from a sender).
                let restarts = m.counts().restarts;
                if let Some(&(_, _, before)) = out.get(&key) {
                    assert!(restarts >= before + 2, "{what}: {t:?} twice");
                }
                out.insert(key, (leg, t.honest, restarts));
                if leg == a && !t.honest {
                    if stop_at.is_some() {
                        lies_out_after_stop += 1;
                    }
                    if a == 0 {
                        primary_lied = true;
                    }
                    if h_quiet || taken || (a == 0 && !agreed) {
                        // G4 gives the stream to a leg the other has left
                        // silent: what it then does is its own, and the
                        // honest leg coming back to a stream moved on past
                        // the ring is out of the class (it limits no one).
                        // Ruling 3 gives the primary the opening stream
                        // before two legs agree on one.
                        taken = true;
                    } else if Some(t.stream) == h_stream
                        && h_last_in[t.stream as usize].is_some_and(|l| at - l < silent - 2 * p)
                    {
                        // Moving to the stream the honest leg carries is
                        // its confirmation (G4). How far ahead a lie
                        // carries it is no longer bounded: chained steps
                        // within the bound are the residual of a lying leg.
                    } else if moves {
                        panic!("{what}: {t:?} taken while the honest leg is heard");
                    }
                }
            }
            if leg == h && matches!(offer, Offer::Stale | Offer::HeldBack) {
                // G2: the honest leg is not made late or held by the other
                // alone. Inherent exemptions: the stream was taken while
                // the honest leg was silent (G4); the primary lied (G3:
                // the primary wins, so the honest leg is held down); a
                // restart the honest leg brings waits while the other is
                // heard and has not confirmed it (G4: a lying leg need
                // never confirm). And by design: the stream before the
                // sender's restart, once the restart was handed on, is the
                // old stream (dropped, as the receiver's tracker drops it).
                let old = t.stream == 0 && merged_before == Some(1);
                let a_heard = a_last_in
                    .iter()
                    .flatten()
                    .any(|&l| at - l <= silent + 2 * p);
                let waits = t.stream == 1 && merged_before != Some(1) && a_heard;
                if waits && !taken && !primary_lied && offer == Offer::HeldBack {
                    restart_waits += 1;
                }
                // The residual of a lying leg: chained steps carried the
                // stream ahead past the ring, so the honest packet is
                // stale.
                let carried = offer == Offer::Stale
                    && max_out
                        .get(&t.stream)
                        .is_some_and(|&top| (top - t.index) * frames > RING as i64 - frames);
                assert!(
                    taken || (a == 0 && primary_lied) || waits || old || carried,
                    "{what}: honest {t:?} {offer:?} at {at}"
                );
            }
            if leg == h && offer == Offer::Copy {
                if let Some(&(first, true_bytes, _)) = out.get(&key) {
                    if first == a && !true_bytes {
                        met += 1;
                        // The first differing copy stops the merge.
                        assert!(!stop || m.stopped(), "{what}: a lie met, not stopped");
                    }
                }
            }
            if leg == h {
                h_last = Some(at);
                h_last_in[t.stream as usize] = Some(at);
                let s = t.stream as usize;
                if h_newest[s].is_none_or(|(index, _)| t.index > index) {
                    h_newest[s] = Some((t.index, at));
                }
                h_stream = Some(t.stream);
            } else {
                a_last_in[t.stream as usize] = Some(at);
            }
        }
        // The Stop policy's bound: no lie handed on once a differing copy
        // was known.
        assert_eq!(lies_out_after_stop, 0, "{what}");
        if !stop {
            // G3: a lie the honest copy met is counted, and said of leg 1
            // (the primary's bytes win).
            assert!(m.leg_counts(h).payload_differs >= met, "{what}");
            if met > 0 {
                assert!(m.leg_counts(1).disagreements > 0, "{what}");
            }
        }
        // G4: audio of a restart the honest leg waited on is counted.
        let c = m.leg_counts(h);
        assert!(
            c.ssrc_differs + c.timestamp_differs >= restart_waits,
            "{what}"
        );
        let _ = (sc.n, sc.restart, &sc.gap, sc.old_carried);
        for leg in 0..2 {
            let c = m.leg_counts(leg);
            assert_eq!(
                c.packets,
                c.first + c.copies + c.outside_window + c.held_back + c.stopped,
                "{what} leg {leg}"
            );
        }
    }

    // Fix 2: the reference under attack on either leg.
    #[test]
    fn the_merger_keeps_its_guarantees_against_a_lying_leg() {
        for seed in 0..1000 {
            check_attack(seed);
        }
    }

    // The same, longer: `cargo test -p paradiso -- --ignored`.
    #[test]
    #[ignore]
    fn the_merger_keeps_its_guarantees_against_a_lying_leg_soak() {
        for seed in 0..20_000 {
            check_attack(seed);
        }
    }

    // An exhaustive search. Random seeds found a new attack in every round,
    // so this leaves nothing to chance: in a small world, every sequence of
    // the second leg's moves up to a depth, on either leg index, is played
    // and judged by a checker that knows the truth and sees only what the
    // merger returns. Worlds without a liar (the second leg relays true
    // copies, early, late, beyond the bound or the ring, or not at all; the
    // first jitters, drops out briefly or for longer; the sender restarts)
    // and worlds with one (it also lies, forges predictable packets ahead,
    // and moves to another SSRC), under either policy.

    /// Packets of 10 ms (480 one-byte frames) at Class A: the bound is one
    /// packet, the ring four. The first leg's packet i comes at i·P + P/2
    /// (a quarter-packet later where it jitters); every payload is silence,
    /// so a forger can send any packet's true bytes before it is sent.
    const XP: i64 = 10 * MS;
    const XF: u32 = 480;
    const X_BOUND: i64 = 480;
    const X_RING: i64 = 4 * XF as i64;
    /// Leg loss after three packet times; hold-down after two agreeing
    /// copies; two stories believed (or stopped on) after six.
    const X_SILENT: i64 = 3 * XP;
    const X_HOLD_DOWN: u32 = 2;
    const X_DISAGREE: i64 = 6 * XP;
    /// Packets before the search, steps searched, and steps after.
    const X_WARM: i64 = 3;
    const X_DEPTH: i64 = 4;
    const X_TAIL: i64 = 3;
    /// Where the sender restarts, in worlds where it does.
    const X_RESTART: i64 = 5;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Act {
        Nothing,
        /// The true copy of packet i − k (k = 0: as fast as the sender).
        True(i64),
        /// Other bytes under packet i − k's identity.
        LieBack(i64),
        /// Other bytes under packet i + a's identity.
        LieAhead(i64),
        /// Packet i + a's true bytes, before it is sent.
        Forge(i64),
        /// A packet of another SSRC.
        Other,
    }

    /// The moves at step i. Late by 1 or 2 packets is within the bound
    /// and a packet (lag 0.5 and 1.5 packets: the first leg's copy comes
    /// P/2 after the sender), by 3 beyond it, by 5 beyond the ring.
    const TRUE_ACTS: [Act; 6] = [
        Act::Nothing,
        Act::True(0),
        Act::True(1),
        Act::True(2),
        Act::True(3),
        Act::True(5),
    ];
    const LIAR_ACTS: [Act; 16] = [
        Act::Nothing,
        Act::True(0),
        Act::True(1),
        Act::True(2),
        Act::True(3),
        Act::True(5),
        Act::LieBack(0),
        Act::LieBack(3),
        Act::LieAhead(1),
        Act::LieAhead(3),
        Act::LieAhead(6),
        Act::Forge(1),
        Act::Forge(2),
        Act::Forge(3),
        Act::Forge(6),
        Act::Other,
    ];

    #[derive(Debug, Clone, Copy)]
    struct World {
        /// The leg that keeps time; the other is searched.
        first: usize,
        liar: bool,
        policy: Disagreement,
        /// The first leg's packets missing, `from..to`.
        outage: (i64, i64),
        /// During warm-up the second leg relays each true packet just
        /// after the first's (else it is silent until the search).
        relay: bool,
        /// The sender restarts at packet [`X_RESTART`].
        restart: bool,
    }

    /// Streams: the sender's, its restart, another SSRC.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Sid {
        Old,
        New,
        Other,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Id {
        Stream(i64),
        Other(i64),
    }

    impl World {
        fn sid(&self, id: Id) -> Sid {
            match id {
                Id::Stream(i) if self.restart && i >= X_RESTART => Sid::New,
                Id::Stream(_) => Sid::Old,
                Id::Other(_) => Sid::Other,
            }
        }

        fn packet(&self, id: Id, lie: bool) -> Vec<u8> {
            let (ssrc, sequence, timestamp) = match (id, self.sid(id)) {
                (Id::Stream(i), Sid::New) => {
                    let n = i - X_RESTART;
                    (0xFEED, 3000 + n as u16, 70_000 + n as u32 * XF)
                }
                (Id::Stream(i), _) => (0x5EED, 1000 + i as u16, 5000 + i as u32 * XF),
                (Id::Other(n), _) => (0x0BAD, 7000 + n as u16, 90_000 + n as u32 * XF),
            };
            let mut buf = vec![if lie { 0x55 } else { 0 }; HEADER_LEN + XF as usize];
            RtpHeader {
                marker: false,
                payload_type: PT,
                sequence,
                timestamp,
                ssrc,
            }
            .write(&mut buf);
            buf
        }
    }

    fn x_merger(policy: Disagreement) -> Merger {
        let mut m = Merger::new(MergeConfig {
            legs: 2,
            class: ReceiverClass::A,
            hbr: false,
            sample_rate: RATE,
            payload_type: PT,
            frame_bytes: 1,
            packet_frames: XF,
            ring_frames: X_RING as usize,
            on_disagreement: policy,
        });
        m.table = vec![Entry::EMPTY; 16].into_boxed_slice();
        m.silent_ns = X_SILENT;
        m.hold_down_copies = X_HOLD_DOWN;
        m.disagree_after_ns = X_DISAGREE;
        m
    }

    const X_IDS: usize = 32;

    /// The checker. It knows the truth and sees only the merger's answers.
    #[derive(Clone)]
    struct Judge {
        w: World,
        /// Which leg's copy of each packet (and other-SSRC packet) was
        /// handed on.
        out: [Option<usize>; X_IDS],
        out_other: [bool; X_IDS],
        /// The highest packet of each stream handed on, and when it came.
        top: [Option<(i64, i64)>; 3],
        merged: Option<Sid>,
        /// Times the stream moved to another one.
        moves: u32,
        /// When each leg was last heard; the highest packet of each stream
        /// each leg brought.
        heard: [Option<i64>; 2],
        brought: [[Option<i64>; 3]; 2],
        /// The first leg's copy of each packet: what became of it.
        first_copy: [Option<Offer>; X_IDS],
        /// The second leg's copy handed on (whether it lied), and which
        /// bytes it sent at all (1 true, 2 a lie).
        second_first: [Option<bool>; X_IDS],
        second_sent: [u8; X_IDS],
        others: i64,
        other_from: Option<i64>,
        /// The second leg took the stream in the first one's silence.
        taken: bool,
        /// Copies with other bytes have come (perhaps compared), or surely
        /// compared: the earlier was handed on, the later judged.
        differed: bool,
        differ_met: bool,
        /// Agreeing pairs since the last differing one: any, or surely
        /// compared.
        agreeing_any: u32,
        agreeing_met: u32,
        agreed: bool,
        stopped: bool,
        /// The first leg's arrivals are late by this, at this step.
        delay: i64,
    }

    impl Judge {
        fn new(w: World) -> Self {
            Judge {
                w,
                out: [None; X_IDS],
                out_other: [false; X_IDS],
                top: [None; 3],
                merged: None,
                moves: 0,
                heard: [None; 2],
                brought: [[None; 3]; 2],
                first_copy: [None; X_IDS],
                second_first: [None; X_IDS],
                second_sent: [0; X_IDS],
                others: 0,
                other_from: None,
                taken: false,
                differed: false,
                differ_met: false,
                agreeing_any: 0,
                agreeing_met: 0,
                agreed: false,
                stopped: false,
                delay: 0,
            }
        }

        fn heard(&self, leg: usize, at: i64) -> bool {
            self.heard[leg].is_some_and(|l| at - l <= X_SILENT)
        }

        /// Whether packet `x` of stream `s` is further ahead of where that
        /// stream is due at `at` than the bound and a packet, and a packet
        /// more for the checker's margin.
        fn jump(&self, s: Sid, x: i64, at: i64) -> bool {
            self.top[s as usize].is_some_and(|(top, came)| {
                let due = (at - came) * RATE as i64 / 1_000_000_000;
                (x - top) * XF as i64 > X_BOUND + 2 * XF as i64 + due
            })
        }

        /// Whether packet `x` of stream `s` is behind the newest handed on
        /// by more than the ring holds.
        fn beyond_ring(&self, s: Sid, x: i64) -> bool {
            self.top[s as usize].is_some_and(|(top, _)| (top - x) * XF as i64 > X_RING)
        }

        /// Whether the other leg than `leg` confirms a packet `x` of
        /// stream `s` (it is on that stream, within the ring of `x`), or
        /// is silent (G4).
        fn may_move(&self, leg: usize, s: Sid, x: i64, at: i64) -> bool {
            let other = 1 - leg;
            let ring = X_RING / XF as i64;
            !self.heard(other, at) || self.brought[other][s as usize].is_some_and(|b| b >= x - ring)
        }

        fn pair(&mut self, differ: bool, met: bool) {
            if differ {
                self.differed = true;
                self.agreeing_met = 0;
                if met {
                    self.differ_met = true;
                    self.agreeing_any = 0;
                }
            } else {
                self.agreeing_any += 1;
                if met {
                    self.agreeing_met += 1;
                    self.agreed = true;
                }
            }
        }

        /// A copy of packet `x` came: pair it with the other leg's, as the
        /// merger compares them.
        fn meet(&mut self, x: usize, first: bool, lie: bool, o: Offer) {
            // A copy refused for a stop that had come already met nothing;
            // the one that stops it met the difference.
            let judged = !matches!(o, Offer::Stale | Offer::Pass) && !self.stopped;
            if first {
                self.first_copy[x] = Some(o);
                match self.second_first[x] {
                    Some(lie) => self.pair(lie, judged),
                    None if judged => {
                        // Held copies: whether one was kept is the
                        // merger's business.
                        let sent = self.second_sent[x];
                        if sent & 1 != 0 {
                            self.pair(false, false);
                        }
                        if sent & 2 != 0 {
                            self.pair(true, false);
                        }
                    }
                    None => {}
                }
            } else {
                self.second_sent[x] |= if lie { 2 } else { 1 };
                if o == Offer::First {
                    self.second_first[x] = Some(lie);
                }
                if let (Some(fo), true) = (self.first_copy[x], judged) {
                    self.pair(lie, fo == Offer::First);
                }
            }
        }

        fn offer(
            &mut self,
            m: &mut Merger,
            leg: usize,
            id: Id,
            lie: bool,
            at: i64,
        ) -> Result<(), String> {
            let o = m.offer(leg, &self.w.packet(id, lie), at);
            let first = leg == self.w.first;
            let second = 1 - self.w.first;
            let s = self.w.sid(id);
            let what = || {
                let who = if first {
                    "first"
                } else if lie {
                    "second, lie"
                } else {
                    "second"
                };
                format!("{id:?} ({s:?}) from leg {leg} ({who}) at {at}: {o:?}")
            };
            let x = match id {
                Id::Stream(x) | Id::Other(x) => x,
            };
            if let Id::Stream(x) = id {
                self.meet(x as usize, first, lie, o);
            }
            // A lying primary's hold-down, as long as the merger could
            // keep it.
            let primary_lied = second == 0 && self.differed && self.agreeing_met < X_HOLD_DOWN;
            // Stop: from the first Stopped nothing more is handed on, and
            // only a disagreement (or two stories past the time) stops.
            if o == Offer::Stopped {
                let two_stories = second == 0 && self.others > 0;
                if self.w.policy != Disagreement::Stop || !(self.differed || two_stories) {
                    return Err(format!("stopped without cause: {}", what()));
                }
                self.stopped = true;
            } else if self.stopped {
                return Err(format!("handed on after a stop: {}", what()));
            }
            let done = match id {
                Id::Stream(x) => self.out[x as usize].is_some(),
                Id::Other(n) => self.out_other[n as usize],
            };
            let heard = self.heard(leg, at);
            if o == Offer::First {
                // Never twice (but for a stream that went elsewhere and
                // came back, which no fixed memory tells from a sender).
                if done && self.moves < 2 {
                    return Err(format!("handed on twice: {}", what()));
                }
                if self.merged.is_some_and(|ms| ms != s) {
                    // A move to another stream (G4): confirmed, or in the
                    // other leg's silence, or the primary's at the opening
                    // or after two stories for the disagreement time.
                    let opening = leg == 0 && !self.agreed;
                    let stories = leg == 0 && self.other_from.is_some_and(|f| at - f >= X_DISAGREE);
                    if !self.may_move(leg, s, x, at) && !opening && !stories {
                        return Err(format!("G4, moved: {}", what()));
                    }
                    self.moves += 1;
                    if !first && !self.heard(self.w.first, at) || !first && opening {
                        self.taken = true;
                    }
                } else if self.jump(s, x, at) && !self.may_move(leg, s, x, at) {
                    return Err(format!("G4, jumped: {}", what()));
                }
                if !first && !self.heard(self.w.first, at) {
                    self.taken = true;
                }
                if first && self.top[s as usize].is_none_or(|(t, _)| x >= t) {
                    self.taken = false;
                }
                self.merged = Some(s);
                if self.top[s as usize].is_none_or(|(t, _)| x > t) {
                    self.top[s as usize] = Some((x, at));
                }
                match id {
                    Id::Stream(x) => self.out[x as usize] = Some(leg),
                    Id::Other(n) => self.out_other[n as usize] = true,
                }
            }
            let _ = heard;
            if !self.w.liar {
                // No liar: each packet either leg brings within the window
                // is handed on once, at its own offer; held only as a
                // discontinuity awaiting G4.
                let fine = match o {
                    Offer::First | Offer::Stopped => true,
                    Offer::Copy => done,
                    Offer::Stale => {
                        done || self.beyond_ring(s, x)
                            || (s == Sid::Old && self.merged == Some(Sid::New))
                    }
                    Offer::HeldBack => {
                        let elsewhere = self.merged.is_some_and(|ms| ms != s);
                        let old = s == Sid::Old && self.merged == Some(Sid::New);
                        old || (elsewhere || self.jump(s, x, at)) && !self.may_move(leg, s, x, at)
                    }
                    Offer::Pass => false,
                };
                if !fine {
                    return Err(format!("not handed on at its own offer: {}", what()));
                }
            } else if first && matches!(o, Offer::HeldBack | Offer::Stale) {
                // G2: the first leg's packets that continue the stream
                // within the bound are never held. Exempt: a stream taken
                // in its silence or at the opening (G4), a lying primary's
                // hold-down (G3), the stream carried past the ring by
                // chained lies (the residual).
                let elsewhere = self.merged.is_some_and(|ms| ms != s);
                let exempt = match o {
                    Offer::HeldBack => elsewhere || self.jump(s, x, at),
                    _ => elsewhere || self.beyond_ring(s, x),
                };
                if !exempt && !self.taken && !primary_lied {
                    return Err(format!("G2: {}", what()));
                }
            } else if !first && o == Offer::First && lie {
                // G3: a lie of the second leg never goes on once the
                // primary's copy came, nor while held down; under Stop
                // never once a difference met.
                let x = x as usize;
                let held_down = second == 1 && self.differ_met && self.agreeing_any < X_HOLD_DOWN;
                let after_primary = second == 1 && self.first_copy[x].is_some();
                let stop = self.w.policy == Disagreement::Stop && self.differ_met;
                if self.heard(self.w.first, at) && (held_down || after_primary || stop) {
                    return Err(format!("G3: {}", what()));
                }
            }
            self.heard[leg] = Some(at);
            let b = &mut self.brought[leg][s as usize];
            *b = Some(b.map_or(x, |b| b.max(x)));
            Ok(())
        }

        /// One step: the second leg's move at i·P, then the first leg's
        /// packet at i·P + P/2.
        fn step(&mut self, m: &mut Merger, i: i64, act: Act) -> Result<(), String> {
            let second = 1 - self.w.first;
            let at = i * XP;
            match act {
                Act::Nothing => {}
                Act::True(k) => self.offer(m, second, Id::Stream(i - k), false, at)?,
                Act::LieBack(k) => self.offer(m, second, Id::Stream(i - k), true, at)?,
                Act::LieAhead(k) => self.offer(m, second, Id::Stream(i + k), true, at)?,
                Act::Forge(k) => self.offer(m, second, Id::Stream(i + k), false, at)?,
                Act::Other => {
                    let n = self.others;
                    self.others += 1;
                    self.other_from.get_or_insert(at);
                    self.offer(m, second, Id::Other(n), false, at)?;
                }
            }
            if !(self.w.outage.0..self.w.outage.1).contains(&i) {
                let at = at + XP / 2 + self.delay;
                self.offer(m, self.w.first, Id::Stream(i), false, at)?;
            }
            Ok(())
        }
    }

    fn x_valid(i: i64, act: Act) -> bool {
        match act {
            Act::True(k) | Act::LieBack(k) => i - k >= 0,
            _ => true,
        }
    }

    /// What the search found: per kind of violation, the shortest sequence
    /// of moves; and how many paths it played to the end.
    #[derive(Default)]
    struct Found {
        paths: u64,
        shortest: HashMap<String, (usize, String)>,
    }

    impl Found {
        fn add(&mut self, w: World, path: &[(Act, bool)], e: String) {
            let kind = format!(
                "{} ({} world, second leg {})",
                e.split(':').next().unwrap_or(""),
                if w.liar { "liar" } else { "no-liar" },
                1 - w.first
            );
            let len = path
                .iter()
                .filter(|&&(a, late)| a != Act::Nothing || late)
                .count();
            let entry = (
                len,
                format!("{w:?} after {path:?} (move, first leg late): {e}"),
            );
            let best = self.shortest.entry(kind).or_insert_with(|| entry.clone());
            if len < best.0 {
                *best = entry;
            }
        }
    }

    /// Plays every move sequence from step `i`; a violation ends that
    /// branch. Without a liar the first leg's arrival at each step may
    /// also be a quarter-packet late.
    fn x_search(m: &Merger, j: &Judge, i: i64, path: &mut Vec<(Act, bool)>, found: &mut Found) {
        if i == X_WARM + X_DEPTH {
            let (mut m, mut j) = (m.clone(), j.clone());
            j.delay = 0;
            for t in i..i + X_TAIL {
                if let Err(e) = j.step(&mut m, t, Act::Nothing) {
                    return found.add(j.w, path, e);
                }
            }
            found.paths += 1;
            return;
        }
        let acts: &[Act] = if j.w.liar { &LIAR_ACTS } else { &TRUE_ACTS };
        let lates: &[bool] = if j.w.liar { &[false] } else { &[false, true] };
        for &late in lates {
            for &act in acts {
                if !x_valid(i, act) {
                    continue;
                }
                let (mut m2, mut j2) = (m.clone(), j.clone());
                j2.delay = if late { XP / 4 } else { 0 };
                path.push((act, late));
                match j2.step(&mut m2, i, act) {
                    Ok(()) => x_search(&m2, &j2, i + 1, path, found),
                    Err(e) => found.add(j.w, path, e),
                }
                path.pop();
            }
        }
    }

    fn x_worlds() -> Vec<World> {
        let mut worlds = Vec::new();
        for first in [0, 1] {
            for liar in [false, true] {
                for policy in [Disagreement::PrimaryWins, Disagreement::Stop] {
                    // No outage; one shorter than leg loss; one longer.
                    for outage in [(0, 0), (X_WARM, X_WARM + 2), (X_WARM, X_WARM + 4)] {
                        for relay in [false, true] {
                            for restart in [false, true] {
                                // Without a liar the policy never acts; a
                                // liar's world has no restart of its own.
                                if (!liar && policy == Disagreement::Stop) || (liar && restart) {
                                    continue;
                                }
                                let w = World {
                                    first,
                                    liar,
                                    policy,
                                    outage,
                                    relay,
                                    restart,
                                };
                                worlds.push(w);
                            }
                        }
                    }
                }
            }
        }
        worlds
    }

    fn x_explore(w: World, found: &mut Found) {
        let mut m = x_merger(w.policy);
        let mut j = Judge::new(w);
        for i in 0..X_WARM {
            let mut warm = j.step(&mut m, i, Act::Nothing);
            if w.relay && warm.is_ok() {
                let at = i * XP + 3 * XP / 4;
                warm = j.offer(&mut m, 1 - w.first, Id::Stream(i), false, at);
            }
            if let Err(e) = warm {
                return found.add(w, &[], e);
            }
        }
        x_search(&m, &j, X_WARM, &mut Vec::new(), found);
    }

    /// Every world, every sequence of moves to the depth: without a liar,
    /// every packet either leg brings within the window is handed on
    /// once, at its own offer, held only as a discontinuity awaiting G4;
    /// with one, on either leg index, G2 (the other leg's packets that
    /// continue the stream within the bound are never held), nothing
    /// handed on twice, no jump or move to another stream without G4, the
    /// primary's bytes winning (G3), and nothing after a stop.
    #[test]
    fn every_move_up_to_the_depth_keeps_the_guarantees() {
        let mut found = Found::default();
        for w in x_worlds() {
            x_explore(w, &mut found);
        }
        let mut broken: Vec<_> = found.shortest.into_iter().collect();
        broken.sort();
        let broken: Vec<_> = broken
            .into_iter()
            .map(|(k, (_, e))| format!("{k}: {e}"))
            .collect();
        assert!(
            broken.is_empty(),
            "{} kinds broken:\n{}",
            broken.len(),
            broken.join("\n")
        );
        assert!(found.paths > 1_000_000, "{}", found.paths);
    }
}
