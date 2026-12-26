// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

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
//! * a packet that would move the stream elsewhere, or jump it further
//!   ahead than the ring, is held back ([`Offer::HeldBack`]) while another
//!   leg delivers the stream (G4 below);
//! * a packet of a leg that brings the stream in another format than
//!   described (see `frame_guard`) is held back while another leg brings one
//!   of the same SSRC as described (another SSRC may be a stranger): the receiver would play silence for it. With no such
//!   leg it goes on, for the receiver to say so;
//! * what the receiver could not use anyway (not RTP, another payload
//!   type, not whole frames) goes on untouched ([`Offer::Pass`]), for the
//!   receiver to count as it does today.
//!
//! # What the merger guarantees, and what it cannot
//!
//! ST 2022-7 protects a stream against loss on a leg; the merger also
//! rides through the delay between the legs and a sender restart. It
//! cannot tell a true copy from a false one: with two legs and nothing
//! authenticated, nobody can tell which copy's bytes are true, nor which
//! leg is late and which early (a liar can forge predictable audio, such
//! as silence, before it is sent). On either leg:
//!
//! * G2. A packet that continues the stream within the ring of where the
//!   stream is due goes on at its own offer, whatever the other leg does:
//!   never held for being early, nor for another leg being late. Due: the
//!   stream's newest packet, moved on in real time since it came (so a
//!   gap both legs lost is no jump). Each leg's lag behind where the
//!   stream was due is measured, as a statistic only
//!   ([`LegCounts::lag_ns`], [`LegCounts::beyond_bound`]).
//! * G3. The first copy of a packet to arrive is the one handed on. A
//!   later copy with other bytes is counted and said, per leg
//!   ([`LegCounts::payload_differs`], [`LegCounts::disagreements`]), and
//!   nothing is held for it. So a stray packet (a faulty device's, under
//!   the stream's identity) within the ring is handed on: its packet
//!   number plays the stray's audio, and the true copy is then counted as
//!   a disagreeing copy. Under [`Disagreement::Stop`] a single differing
//!   copy stops the merge ([`Offer::Stopped`]) until [`Merger::reset`]:
//!   Stop is for those who prefer silence to doubt.
//! * G4. As a single-leg receiver given the same packets, but for the
//!   residuals below ([`crate::receiver::Receiver`] takes a new SSRC
//!   only after 50 packets of it in a row, a restart under its sender's
//!   SSRC at once). A leg delivers the stream while its latest packet
//!   continued it (handed on, or a copy of one) and came within
//!   [`DOWN_PACKETS`] packet times, and never less than
//!   [`DOWN_FLOOR_NS`] (10 ms). A
//!   packet of another stream (another SSRC, or the stream's SSRC with
//!   numbers that do not continue it), or one jumping further ahead than
//!   the ring, is followed as follows (stage 4 PM rulings):
//!   - Another SSRC or a jump, on any leg: as the last of a run of at
//!     least [`FOLLOW_AFTER`] (50) packets and [`FOLLOW_FLOOR_NS`]
//!     (50 ms) of media, with no leg bringing the stream between them
//!     (each packet of the stream handed on, or a copy of one, starts
//!     every other leg's run over), and no other leg delivering at the
//!     last. So a pause or burst loss of the leg played shorter than
//!     50 ms and 50 packet times, whatever the packet time, never moves
//!     the stream to another SSRC. (At packet times under 1 ms this is
//!     slower than one leg alone, which takes a new SSRC after 50
//!     packets: the ruled cost.)
//!   - The stream's SSRC with numbers that do not continue it, on a leg
//!     whose path carries the stream (it brought the stream, and has not
//!     since been said to disagree, gone away or been joined again): at
//!     once while no other leg delivers the stream, as a single-leg
//!     receiver takes it, being that path's sender restarting. On any
//!     other leg (a misconfigured or unpaired sender, or one said to
//!     disagree since): the run above.
//!   - At once, either kind, when no leg (this one included) delivers the
//!     stream and another leg's latest packet, within the down time, was
//!     held back for the same stream: both paths bring that restart. The
//!     limit, plainly: a foreign sender that both legs bring (or one leg
//!     bringing both streams, and the other the foreign one) is followed
//!     once the leg played has been silent for the down time.
//!
//!   A lone stray is counted and ignored ([`LegCounts::ssrc_differs`],
//!   [`LegCounts::timestamp_differs`], [`LegCounts::jumps_held`]) whatever
//!   the other leg does, unless it is under the stream's SSRC on a leg
//!   that brought the stream with none delivering (as one leg alone).
//!   Never within the down time after a restart was followed under the
//!   stream's SSRC.
//!   So the stream is opened by whichever leg delivers first; two legs on
//!   two streams from the start follow the first, and the other leg, held
//!   for [`DISAGREE_AFTER_NS`], is counted and said to disagree. A
//!   restart one leg sees first is followed when the other leg brings it
//!   too (its latest packet is then no longer of the old stream), or has
//!   been down for the time above (as one leg alone, with the run above
//!   under a new SSRC). Held packets are not kept: the slower
//!   leg's copies bring them.
//!
//! A stranger. A sender that restarts stops being the one it was, so an SSRC
//! that a leg brought *beside* the stream, for [`DISAGREE_AFTER_NS`] while
//! another leg delivered it, is another sender's, and the rules above do
//! not follow it when the stream falls silent (unless both legs bring it):
//! the merger hands on nothing ([`Merger::not_followed`]) until the stream
//! is back, a new SSRC comes, or it is told which leg to take
//! ([`Merger::choose`]). One seen beside it for less than that is followed as a
//! restart, since it may be one. Then, if the SSRC the stream had before
//! comes back on a leg that never brought the new one, at about its place in
//! real time, for a run of [`FOLLOW_AFTER`] packets and
//! [`FOLLOW_FLOOR_NS`], it was no restart, and the stream goes back to it
//! although the other is still delivered. (A path that is merely late by
//! more than the ring brings the old stream too, but behind its place.) What
//! cannot be known: which of two is the right one where the stranger was
//! heard first, or where the true sender comes back under a new SSRC while a
//! stranger is followed. Only the SSRC tells here: a stranger with the
//! stream's own is judged by the rules above.
//!
//! A sender restart is outside the hitless guarantee: it breaks the audio
//! anyway. In steady state the merger is never worse than one leg. A
//! restart with no other fault loses at most the larger of the difference
//! between the paths and the delivering time above of the new stream (a
//! packet of the restart that the slower leg loses, while the faster is
//! held for the slower still delivering the old stream). A second fault
//! while the merger settles on the new stream makes that longer: a loss
//! or a stall on a leg, by as long as it lasts; a stray of the new stream
//! ahead of it, followed while no leg delivers (never within the
//! delivering time after a followed restart), by the stray's lead less
//! the ring, however long that lead: the true packets further behind it
//! than the ring are stale until the stream reaches the stray's place,
//! where a single-leg receiver would start again after 50 too late. Then
//! steady state holds again. Either way it never goes back: a packet of
//! the old stream, after the restart was followed, is counted and
//! dropped ([`MergeCounts::old_stream`]), and none is handed on twice.
//!
//! One residual outside the restart: a stray under the stream's SSRC
//! whose numbers do not continue it, coming while no other leg delivers
//! the stream, is followed as one leg alone follows it. The receiver then
//! drops the true stream's packets that follow as too late, up to the 50
//! after which it starts again: the same as one leg, but said here.
//!
//! A known limit, two faults at once in steady state: a stray under the
//! stream's SSRC on a leg that brought the stream, during a burst loss on
//! the other (longer than the delivering time), is followed, and the
//! merger does not go back for the delivering time after it (10 ms, or 8
//! packet times if longer): the other leg's packets in that time are
//! lost, where that leg alone would play them, and so are its late
//! packets not past the newest handed on before the stray (as when that
//! leg stalled rather than lost them). After it, every packet is handed
//! on again. A leg that never brought the stream needs the run above, so
//! its lone stray is held.
//!
//! The same, for a leg re-patched: a leg that brought the stream and then
//! alone takes another timestamp base under its SSRC is taken as its
//! sender restarting, followed once the leg played has been silent for
//! the down time, until that leg is said to disagree: [`DISAGREE_AFTER_NS`]
//! (1 s) held with nothing agreeing, or sooner if its interface goes away
//! or its group is joined again. After that it needs the run. Likewise,
//! one leg carrying both the stream and another sender under the same
//! SSRC (a second sender on that path) is followed on such a packet once
//! no other leg delivers; within that second, a stream so followed
//! stays, as the leg played's packets are then held. And after a degrade
//! to such a leg, with the other leg back on the old stream, both legs
//! have brought the stream: each pause of the leg played of the down time
//! or longer moves the stream to the other leg (one restart-sized break
//! each), and each move ends the held leg's second, so while such pauses
//! come less than [`DISAGREE_AFTER_NS`] apart the stream alternates, once
//! per pause. A second with no such pause and the leg held is said to
//! disagree, which ends it.
//!
//! A stream may go back in its own numbers: a sender that takes them from
//! its clock, once that is stepped. Its packets are then ones a leg has
//! brought before, by their numbers, with other audio. They are followed as
//! a restart once a leg brings a run of them ([`FOLLOW_AFTER`] packets and
//! [`FOLLOW_FLOOR_NS`], moving on) while no other leg delivers the stream;
//! until then they are dropped as copies, or as too far behind. So a leg
//! that repeats packets between new ones moves nothing. Two costs: a lone
//! leg that repeats 50 ms of its past without a break is played so, and one
//! that brought a stray far ahead is, alone, followed back to what is due
//! (as on one leg).
//!
//! The wiring stage must filter each leg before the merger, by what the
//! stream's description says (source address, a source-specific join, the
//! SSRC where given): a leg joined to the wrong group, or hearing another
//! sender from the start, whose packets come first, is followed first,
//! since the merger alone cannot tell which stream is wanted.
//!
//! What a lying leg can still do, plainly ([`Disagreement::Stop`] turns
//! byte disagreements into a stop; only authenticated audio defends
//! fully):
//!
//! * Carry the stream ahead, up to the ring in one step or further by
//!   chained steps, so that the honest leg's packets come behind the
//!   stream and, past the ring, are stale; the honest leg then no longer
//!   delivers the stream, and the liar may take it anywhere.
//! * Substitute audio with copies that come first.
//! * Take the stream elsewhere while the honest leg is down.
//!
//! A packet is known by its SSRC, sequence number and timestamp, compared
//! in full, in a table of fixed size indexed by sequence number. The table
//! spans the receiver's ring and twice the class's bound, in packets, and
//! at least 1,024 slots. Memory is fixed at construction;
//! [`Merger::offer`] allocates nothing.
//!
//! A sender restart is kept as a single-leg receiver sees it: the new
//! stream comes out once, from its first packet followed (G4), and the
//! receiver's own restart handling runs on it. A packet of the stream as
//! it was before the restart is the old stream, as the receiver's tracker
//! has it: one not past the old stream's newest packet is dropped at any
//! time, and one past it within the delivering time after the restart was
//! followed; never handed on twice, never taken back to.
//!
//! Standard references are by clause only: ST 2022-7:2019 clause 6 (the
//! copies are identical in RTP header and payload), clause 7 and its
//! Table 1 (receiver classes and the bound on the path differential each
//! must tolerate), Annex A (matching copies by sequence number and
//! timestamp) and Annex B (counts per leg).

// The receive session's packet loop uses the merger for a stream received
// on two or more legs (`ReceiveSession::start_redundant`). The few items
// marked as unused outside the tests (the `Stop` policy's way out, the
// sizes, the merged counts) are for a later stage that offers them.

use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::rtp::RtpPacket;

use crate::frame_guard::{FrameGuard, Heard};

/// The most legs one merger takes.
pub(crate) const MAX_LEGS: usize = 4;

/// A leg not heard for this long (or 20 packet times, if longer) is
/// silent: it no longer counts as protecting the stream.
pub(crate) const LEG_SILENT_NS: i64 = 50_000_000;

/// Packet times after which a leg that has brought nothing of the stream
/// no longer delivers it (G4), so that another leg's restart is followed.
/// Short, because a restart one leg brings just after the other went down
/// is held until then; not shorter, because a working leg's arrivals
/// bunch under jitter. Eight, and never under [`DOWN_FLOOR_NS`].
pub(crate) const DOWN_PACKETS: i64 = 8;

/// The least time a leg counts as delivering after its latest packet of
/// the stream (10 ms): above ordinary host stalls before arrival stamping
/// and Class A's skew, below the leg-loss time ([`LEG_SILENT_NS`]).
pub(crate) const DOWN_FLOOR_NS: i64 = 10_000_000;

/// Packets in a row under another SSRC (or beyond the ring ahead) that
/// one leg must bring before the stream follows them: the run a
/// single-leg receiver needs before taking a new sender (50 packets,
/// `receiver::RESTART_AFTER`). A lone stray is counted and ignored.
pub(crate) const FOLLOW_AFTER: u32 = 50;

/// The least media time a run of packets of another stream must span
/// before the stream follows them (50 ms), whatever the packet time: at
/// 125 us packets, [`FOLLOW_AFTER`] packets are only 6.25 ms (PM ruling,
/// stage 4).
pub(crate) const FOLLOW_FLOOR_NS: i64 = 50_000_000;

/// Packets of a leg found to be in another format that still go on although
/// another leg brings the stream as described: the receiver takes three
/// that follow each other to find it too, and one or two before may be held
/// for their timestamps.
const WRONG_HANDED_ON: u8 = 4;

/// A leg held back for this long with nothing agreeing in between is
/// taken to disagree with the stream (see [`LegState::Disagrees`]).
pub(crate) const DISAGREE_AFTER_NS: i64 = 1_000_000_000;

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
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReceiverClass {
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
    pub fn pd_bound_ns(self, hbr: bool) -> i64 {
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
    /// The first copy to arrive stands; a later one with other bytes is
    /// counted and said, and nothing is held for it.
    #[default]
    FirstWins,
    /// Trust neither: from the first copy found to differ, nothing more
    /// is handed on ([`Offer::Stopped`]) until [`Merger::reset`], for the
    /// session to stop the stream and say why. A single stray copy stops
    /// the merge.
    Stop,
    // Room for a third: packets authenticated, so the true copy is known.
}

/// What a merger needs to know of the stream.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeConfig {
    /// Legs, 1 to [`MAX_LEGS`]; none is preferred.
    pub(crate) legs: usize,
    pub(crate) class: ReceiverClass,
    /// The stream carries 270 Mbit/s or more (see [`ReceiverClass::C`]).
    pub(crate) hbr: bool,
    pub(crate) sample_rate: u32,
    pub(crate) payload_type: u8,
    /// The stream's encoding and channels: a payload is usable when it
    /// holds a whole number of frames ([`Encoding::whole_frames`]).
    pub(crate) encoding: Encoding,
    pub(crate) channels: usize,
    /// Frames in a packet, as described: for the size of the table and
    /// the times a leg is judged by only. What continues the stream is
    /// learnt from the packets, as on one leg (a sender's packets may be
    /// another size than its description says).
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
    /// A copy of a packet already handed on: drop it.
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
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegState {
    /// Never heard.
    Absent,
    /// Heard within the leg-silent time (50 ms, or 20 packet times if
    /// longer), and agreeing with the stream.
    Active,
    /// Heard once, but not within the leg-silent time.
    Silent,
    /// Held back for a second for another stream, or the merge stopped
    /// for copies that disagreed in their bytes.
    Disagrees,
}

/// What came on one leg. Its own loss, reordering and restarts are counted
/// from its own packets alone, exactly as
/// [`crate::receiver::ReceiveCounts`] counts them for a single stream,
/// except for a gap that ends a silence (see `silent` and `away`).
/// Read from a session with
/// [`crate::receive_session::ReceiveSession::leg_counts`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LegCounts {
    /// Packets taken on the leg (not those passed on as unusable).
    pub packets: u64,
    /// Packets this leg delivered first, so handed on.
    pub first: u64,
    /// Copies that came after another's, so dropped.
    pub copies: u64,
    /// Packets the leg skipped while it was being heard: its own loss.
    /// A gap that ends a silence longer than the leg-silent time
    /// (50 ms, or 20 packet times if longer) is booked in `silent` or
    /// `away` instead.
    pub lost: u64,
    /// Packets that came late, after a later one of the leg's own, and filled
    /// a gap (a loss taken back).
    pub reordered: u64,
    /// The leg's own repeats of a packet among the last it remembers.
    pub duplicates: u64,
    /// Packets that came with another SSRC than the leg's stream had.
    pub ssrc_changes: u64,
    /// Packets of the same SSRC whose sequence number did not continue the
    /// leg's stream.
    pub sequence_restarts: u64,
    /// Packets of the same SSRC with the next sequence number but a
    /// timestamp that did not continue the leg's stream.
    pub timestamp_jumps: u64,
    /// Packets of the leg's stream as it was before its last restart.
    pub old_stream: u64,
    /// Packets only this leg delivered: the other legs' losses it
    /// repaired. Booked when the packet leaves the merger's table (about
    /// the receiver's ring later), or when every leg falls silent.
    pub only_here: u64,
    /// Packets dropped as further behind the stream than the receiver's
    /// ring holds.
    pub outside_window: u64,
    /// Packets and copies more than the class's bound behind the stream,
    /// but within the ring: a leg that late protects less than the class
    /// claims.
    pub beyond_bound: u64,
    /// Packets held back, for any reason below.
    pub held_back: u64,
    /// Held back for another SSRC than the stream's.
    pub ssrc_differs: u64,
    /// Held back for the same SSRC with a sequence and timestamp that do
    /// not continue the stream (another timestamp or sequence base).
    pub timestamp_differs: u64,
    /// Held back for jumping further ahead than the ring of where the
    /// stream is due while another leg delivers the stream.
    pub jumps_held: u64,
    /// Held back for another format than described (other channels or
    /// sample size), while another leg brings the stream as described.
    pub format_differs: u64,
    /// Copies whose bytes (header extension, payload or its length)
    /// differ from another leg's copy under the same SSRC, sequence and
    /// timestamp.
    pub payload_differs: u64,
    /// Times the leg was found to disagree: a copy with other bytes than
    /// the one handed on, or held back for another stream for 1 s
    /// (counted once each time).
    pub disagreements: u64,
    /// Packets passed on unjudged, as not usable audio of the stream (not
    /// RTP, another payload type, not whole frames): the receiver counts
    /// them rejected.
    pub unusable: u64,
    /// Packets refused once the merge stopped for copies that disagreed.
    pub stopped: u64,
    /// The leg's arrival jitter, as RFC 3550 defines it, in nanoseconds.
    pub jitter_ns: f64,
    /// How far behind where the stream was due its packets came, smoothed
    /// as the jitter is, in nanoseconds: a statistic only. Near zero for
    /// the leg the stream comes from, about the path differential for a
    /// slower one; more than the class's bound means it protects less
    /// than the class claims (see `beyond_bound`).
    pub lag_ns: f64,
    /// Packets the leg missed while it was silent (heard before, then not
    /// for longer than the leg-silent time) and its interface was there:
    /// an outage of the path, booked when the leg is heard again.
    pub silent: u64,
    /// Packets the leg missed while its interface was gone (see
    /// [`crate::anchor::ReceiveEvent::LegInterfaceGone`]), booked when it
    /// is heard again.
    pub away: u64,
    /// Packets left out before the merger for their source address (the
    /// leg's source filter), not counted above.
    pub foreign: u64,
}

/// Words in a [`LegCounts`] as published.
pub(crate) const LEG_COUNT_WORDS: usize = 27;

impl LegCounts {
    pub(crate) fn words(&self) -> [u64; LEG_COUNT_WORDS] {
        [
            self.packets,
            self.first,
            self.copies,
            self.lost,
            self.reordered,
            self.duplicates,
            self.ssrc_changes,
            self.sequence_restarts,
            self.timestamp_jumps,
            self.old_stream,
            self.only_here,
            self.outside_window,
            self.beyond_bound,
            self.held_back,
            self.ssrc_differs,
            self.timestamp_differs,
            self.jumps_held,
            self.payload_differs,
            self.disagreements,
            self.unusable,
            self.stopped,
            self.jitter_ns.to_bits(),
            self.lag_ns.to_bits(),
            self.silent,
            self.away,
            self.foreign,
            self.format_differs,
        ]
    }

    pub(crate) fn from_words(w: [u64; LEG_COUNT_WORDS]) -> Self {
        LegCounts {
            packets: w[0],
            first: w[1],
            copies: w[2],
            lost: w[3],
            reordered: w[4],
            duplicates: w[5],
            ssrc_changes: w[6],
            sequence_restarts: w[7],
            timestamp_jumps: w[8],
            old_stream: w[9],
            only_here: w[10],
            outside_window: w[11],
            beyond_bound: w[12],
            held_back: w[13],
            ssrc_differs: w[14],
            timestamp_differs: w[15],
            jumps_held: w[16],
            payload_differs: w[17],
            disagreements: w[18],
            unusable: w[19],
            stopped: w[20],
            jitter_ns: f64::from_bits(w[21]),
            lag_ns: f64::from_bits(w[22]),
            silent: w[23],
            away: w[24],
            foreign: w[25],
            format_differs: w[26],
        }
    }
}

/// Reads one leg's [`LegCounts`] from any thread, without a lock: the
/// receiving thread publishes them after each of the leg's packets, and
/// this reads them as one set. It goes on working after the session is
/// dropped (the counts then stay as they were).
#[derive(Clone)]
pub struct LegCountsReader {
    counts: std::sync::Arc<[crate::ring::Snapshot<LEG_COUNT_WORDS>]>,
    leg: usize,
}

impl LegCountsReader {
    pub(crate) fn new(
        counts: std::sync::Arc<[crate::ring::Snapshot<LEG_COUNT_WORDS>]>,
        leg: usize,
    ) -> Self {
        LegCountsReader { counts, leg }
    }

    /// The counts as of the leg's last packet. Waits out a packet being
    /// counted this instant, as [`crate::receiver::CountsReader::read`]
    /// does.
    pub fn read(&self) -> LegCounts {
        LegCounts::from_words(self.counts[self.leg].read())
    }

    /// [`LegCountsReader::read`], or `None` if a packet is being counted
    /// this instant. Never waits.
    pub fn try_read(&self) -> Option<LegCounts> {
        self.counts[self.leg].try_read().map(LegCounts::from_words)
    }
}

impl std::fmt::Debug for LegCountsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegCountsReader")
            .field("leg", &self.leg)
            .field("counts", &self.read())
            .finish()
    }
}

/// What a leg disagrees with the stream in (see
/// [`crate::anchor::ReceiveEvent::LegsDisagree`]).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegDisagreement {
    /// Its packets carry another SSRC.
    Ssrc,
    /// The same SSRC, with sequence numbers and timestamps that do not
    /// continue the stream (another timestamp or sequence base).
    Timestamps,
    /// Its packets jump further ahead of the stream than the receiver's
    /// ring.
    Jump,
    /// Its packets are in another format than described (other channels or
    /// sample size), and another leg's are as described.
    Format,
}

impl std::fmt::Display for LegDisagreement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LegDisagreement::Ssrc => "another SSRC",
            LegDisagreement::Timestamps => "timestamps or sequence numbers on another base",
            LegDisagreement::Jump => "packets further ahead",
            LegDisagreement::Format => "another sample format",
        })
    }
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
    /// Of `restarts`, those in which the stream went back in its own
    /// numbers.
    pub(crate) steps_back: u64,
}

/// A packet's identity and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Head {
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
    frames: u32,
}

/// The timestamp a packet's stream would have at sequence number 0: the
/// same for every packet of one stream (modulo 2^32), so two copies of a
/// restarted stream agree on it.
fn base(h: Head) -> u32 {
    h.timestamp
        .wrapping_sub((h.sequence as u32).wrapping_mul(h.frames))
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
/// would count of that leg alone; clearing is O(1) (by epoch). The
/// merged stream is tracked the same way: the description's packet size
/// is not trusted for it (a sender whose packets are another size plays
/// on one leg, so it must on two). A fixed size, where a packet's place
/// in the stream is its timestamp over that size, is kept for tests.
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
    #[cfg_attr(not(test), allow(dead_code))]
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
/// Its `only_here` has been booked.
const SETTLED: u8 = 1;

/// One packet handed on: 24 bytes.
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
    /// The leg whose copy was handed on; [`EMPTY`] if none.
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
    Format,
}

#[derive(Clone)]
struct Leg {
    track: Track,
    /// Whether its packets are in the format described, and the SSRC they
    /// were judged under.
    guard: (u32, FrameGuard),
    /// Packets in a row since they were found not to be.
    wrong_run: u8,
    /// When it last brought one that is, by the packet before it.
    fits_at: Option<i64>,
    counts: LegCounts,
    /// Last packet taken, at all.
    heard: Option<i64>,
    last_arrival: Option<(i64, u32)>,
    /// When its latest packet came, if that was one of the stream handed
    /// on (handed on, or a copy of one): it delivers the stream (G4).
    delivered: Option<i64>,
    /// Held back for another stream, with nothing agreeing since.
    differs_since: Option<i64>,
    /// Counted in `disagreements` for the current run of being held back.
    told: bool,
    /// Packets in a row that would move the stream to another stream
    /// (another SSRC, or another timestamp base) or jump it beyond the
    /// ring, since any leg last brought the stream.
    run: u32,
    /// The media time those packets span, in frames.
    run_frames: u64,
    /// The stream its latest packet was held back for, when it was held
    /// for another stream: (SSRC, timestamp base, when). It counts as
    /// agreement for [`DOWN_FLOOR_NS`]-ish (the down time) only, and is
    /// cleared when another leg brings the stream or the leg goes away.
    held_mark: Option<(u32, u32, i64)>,
    /// The SSRC it brought beside the stream, for a second or more while
    /// another leg delivered that: another sender's, not a restart.
    beside: Option<u32>,
    /// Packets in a row of the stream before the last change of SSRC, and
    /// the media time they span: that sender is back.
    back: (u32, u64),
    /// When it last brought the stream (a packet handed on, or a copy of
    /// one in the current epoch): its path has carried the stream, so a
    /// new stream on it is that path's sender restarting.
    brought: Option<i64>,
    /// Its interface went away since it was last heard: the gap its next
    /// packet ends is booked as `away`.
    away: bool,
    /// The packets it brings a second time, one after the other: the last of
    /// them, and how many (see [`Leg::brings_again`]).
    again: Option<(Head, u32)>,
}

impl Leg {
    fn new() -> Self {
        Leg {
            track: Track::new(None),
            guard: (0, FrameGuard::default()),
            wrong_run: 0,
            fits_at: None,
            counts: LegCounts::default(),
            heard: None,
            last_arrival: None,
            delivered: None,
            differs_since: None,
            told: false,
            run: 0,
            run_frames: 0,
            held_mark: None,
            beside: None,
            back: (0, 0),
            brought: None,
            away: false,
            again: None,
        }
    }

    /// `h` is before the leg's own newest packet: `had` when it brought it
    /// before, or that is too long ago to know. One it didn't have (lost the
    /// first time, or passed by a stray ahead of its time) takes some from the
    /// count, so that only a leg that repeats nearly all counts up. So does
    /// one a little out of its order, which leaves the last as it is.
    fn brings_again(&mut self, h: Head, had: bool) {
        if let Some((last, run)) = self.again {
            match self.track.continues(last, h) {
                Some(0) => return,
                Some(-8..=-1) => {
                    self.again = Some((last, run.saturating_sub(4)));
                    return;
                }
                _ => {}
            }
        }
        let moves_on = |last: Head| matches!(self.track.continues(last, h), Some(1..));
        let run = match self.again {
            Some((last, run)) if moves_on(last) => run,
            _ => 0,
        };
        let run = match had {
            true => run.saturating_add(1),
            false => run.saturating_sub(4),
        };
        self.again = Some((h, run));
    }

    /// Its run of packets of another stream starts over.
    fn end_run(&mut self) {
        self.run = 0;
        self.run_frames = 0;
    }

    /// Whether it delivers the stream at `now` (G4).
    fn delivering(&self, now: i64, down_ns: i64) -> bool {
        self.delivered
            .is_some_and(|at| now.saturating_sub(at) <= down_ns)
    }

    /// Its latest packet was one of the stream handed on.
    fn delivers(&mut self, now: i64) {
        self.delivered = Some(now);
        self.end_run();
        self.differs_since = None;
        self.told = false;
    }
}

/// Merges the legs of one stream (see the [module](self) documentation).
#[derive(Clone)]
pub(crate) struct Merger {
    config: MergeConfig,
    /// The class's bound, in frames.
    bound_frames: i64,
    /// The ring, in frames.
    window_frames: i64,
    /// [`LEG_SILENT_NS`] and [`DOWN_PACKETS`] as times; the tests shorten
    /// them, with the table, to search small cases.
    silent_ns: i64,
    down_ns: i64,
    /// [`FOLLOW_FLOOR_NS`] in frames.
    follow_frames: u64,
    table: Box<[Entry]>,
    /// The stream handed on.
    merged: Track,
    legs: Box<[Leg]>,
    counts: MergeCounts,
    /// Bumped at each restart handed on: entries of an earlier epoch are
    /// the old stream's.
    epoch: u16,
    /// The packet a return to the old stream began with: nothing before
    /// it in that stream is handed on again.
    epoch_start: Option<Head>,
    /// Frames the stream moved on in this epoch.
    advanced: u64,
    /// When the stream's newest packet handed on came.
    newest_at: Option<i64>,
    /// When a restart was last followed: a new stream, or a return to the
    /// old one on another leg than the one that made the restart before.
    restarted_at: Option<i64>,
    /// The leg whose packet started the stream or made the last restart
    /// followed.
    restarted_by: Option<usize>,
    /// The stream before a change of SSRC that was taken for a restart: its
    /// newest packet, when that came, and when it was left.
    left: Option<(Head, i64, i64)>,
    /// The leg whose stream is to be taken next ([`Merger::choose`]).
    chosen: Option<usize>,
    /// Copies disagreed under [`Disagreement::Stop`].
    stopped: bool,
}

impl Merger {
    /// A merger for `config.legs` legs. Panics if that is 0 or more than
    /// [`MAX_LEGS`], or if the frame size, packet size, rate or ring is 0.
    pub(crate) fn new(config: MergeConfig) -> Self {
        // The session filters each leg by its source list (and joins for
        // it) before the merger; no SSRC is described to filter by.
        // TODO(ST 2022-7 stage 5): a loopback test of a sender restart
        // with loss on the slower leg, judged on what plays.
        assert!(
            (1..=MAX_LEGS).contains(&config.legs),
            "1 to {MAX_LEGS} legs, not {}",
            config.legs
        );
        assert!(
            config.channels > 0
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
            bound_frames,
            window_frames,
            silent_ns: LEG_SILENT_NS.max(20 * packet_ns),
            down_ns: (DOWN_PACKETS * packet_ns).max(DOWN_FLOOR_NS),
            follow_frames: (FOLLOW_FLOOR_NS as u128 * rate).div_ceil(1_000_000_000) as u64,
            table: vec![Entry::EMPTY; slots].into_boxed_slice(),
            merged: Track::new(None),
            legs: (0..config.legs).map(|_| Leg::new()).collect(),
            counts: MergeCounts::default(),
            epoch: 0,
            epoch_start: None,
            advanced: 0,
            newest_at: None,
            restarted_at: None,
            restarted_by: None,
            left: None,
            chosen: None,
            stopped: false,
        }
    }

    /// Whether copies disagreed under [`Disagreement::Stop`], so that
    /// nothing is handed on until [`Merger::reset`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn stopped(&self) -> bool {
        self.stopped
    }

    /// Starts afresh, as if new, keeping the counts and the memory: the
    /// way out of [`Merger::stopped`]. The next packet is a stream's
    /// first.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        self.table.fill(Entry::EMPTY);
        self.merged.restart();
        for l in self.legs.iter_mut() {
            l.track.restart();
            l.heard = None;
            l.last_arrival = None;
            l.delivered = None;
            l.differs_since = None;
            l.told = false;
            l.end_run();
            l.held_mark = None;
            l.beside = None;
            l.back = (0, 0);
            l.brought = None;
            l.away = false;
            l.again = None;
        }
        self.epoch = 0;
        self.epoch_start = None;
        self.advanced = 0;
        self.newest_at = None;
        self.restarted_at = None;
        self.restarted_by = None;
        (self.left, self.chosen) = (None, None);
        self.stopped = false;
    }

    /// Packets the table remembers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn window_packets(&self) -> usize {
        self.table.len()
    }

    /// The stream's sample rate.
    pub(crate) fn sample_rate(&self) -> u32 {
        self.config.sample_rate
    }

    /// The class's bound on the path differential, in frames.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn bound_frames(&self) -> i64 {
        self.bound_frames
    }

    /// Bytes this merger holds, all of it allocated by [`Merger::new`].
    #[cfg_attr(not(test), allow(dead_code))]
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
    #[cfg_attr(not(test), allow(dead_code))]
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

    /// Leg `leg`'s interface went away: the gap its next packet ends is
    /// booked as [`LegCounts::away`], not as loss.
    pub(crate) fn note_away(&mut self, leg: usize) {
        let l = &mut self.legs[leg];
        l.away = true;
        l.held_mark = None;
        l.brought = None;
    }

    /// Leg `leg`'s group was joined again (its interface back): what it
    /// brings now has to bring the stream again to count as its path.
    pub(crate) fn note_rejoined(&mut self, leg: usize) {
        let l = &mut self.legs[leg];
        l.held_mark = None;
        l.brought = None;
    }

    /// When leg `leg` was last heard, by the caller's clock.
    pub(crate) fn last_heard(&self, leg: usize) -> Option<i64> {
        self.legs[leg].heard
    }

    /// The leg-silent time: [`LEG_SILENT_NS`], or 20 packet times if
    /// longer.
    pub(crate) fn silent_ns(&self) -> i64 {
        self.silent_ns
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

    /// The leg other than `except` that last brought the stream (a packet
    /// of it handed on, or a copy): the one played. Legs held back
    /// themselves come after those that are not (with three or four legs,
    /// another leg may disagree too). The first other leg when none has.
    pub(crate) fn playing_leg(&self, except: usize) -> usize {
        (0..self.legs.len())
            .filter(|&leg| leg != except)
            .max_by_key(|&leg| {
                (
                    !self.held_back(leg),
                    self.legs[leg].delivered,
                    std::cmp::Reverse(leg),
                )
            })
            .unwrap_or(0)
    }

    /// Whether leg `leg`'s interface was said to go away
    /// ([`Merger::note_away`]) since it was last heard.
    pub(crate) fn noted_away(&self, leg: usize) -> bool {
        self.legs[leg].away
    }

    /// Whether leg `leg` is held back for another stream (another SSRC,
    /// other timestamps, a jump) with nothing of the stream since: heard,
    /// it repairs nothing, though not yet found to disagree
    /// ([`LegState::Disagrees`] comes after a second of it).
    pub(crate) fn held_back(&self, leg: usize) -> bool {
        self.legs[leg].differs_since.is_some()
    }

    /// The stream is the one leg `leg` brings: taken with the leg's next
    /// packet, whatever the others bring, whose streams are then others'.
    /// For who knows more than the packets say (an announcement, an
    /// address).
    pub(crate) fn choose(&mut self, leg: usize) {
        self.chosen = (leg < self.legs.len()).then_some(leg);
    }

    /// Whether the stream is silent while leg `leg` brings another sender's,
    /// not followed because it was heard beside the stream. Not for a while
    /// more than the leg-silent time, as both may have ended.
    pub(crate) fn not_followed(&self, leg: usize, now_ns: i64) -> bool {
        let within = |at: Option<i64>, ns| at.is_some_and(|at| now_ns.saturating_sub(at) <= ns);
        let l = &self.legs[leg];
        l.beside.is_some()
            && l.beside == Some(l.guard.0)
            && within(l.heard, self.silent_ns)
            && !within(self.newest_at, 3 * self.silent_ns)
    }

    /// Whether leg `leg`, which brought `h`, brings the sender back that the
    /// stream was left for another's by mistake: see the module's text.
    fn comes_back(&self, leg: usize, h: Head, now: i64) -> bool {
        let Some((last, last_at, left_at)) = self.left else {
            return false;
        };
        let l = &self.legs[leg];
        let (run, frames) = l.back;
        if h.ssrc != last.ssrc
            || run < FOLLOW_AFTER
            || frames < self.follow_frames
            || l.brought.is_some_and(|at| at >= left_at)
        {
            return false;
        }
        let passed_ns = i128::from(now.saturating_sub(last_at));
        let due = passed_ns * i128::from(self.config.sample_rate) / 1_000_000_000;
        // Late, if on the timeline it had; begun again if on another.
        let late = due + i128::from(behind(last, h));
        self.merged.continues(last, h).is_none() || late <= i128::from(self.window_frames)
    }

    /// The streams the legs other than `leg` bring are other senders'.
    fn others_are_beside(&mut self, leg: usize, ssrc: u32) {
        for (other, l) in self.legs.iter_mut().enumerate() {
            if other != leg && l.heard.is_some() && l.guard.0 != ssrc {
                l.beside = Some(l.guard.0);
            }
        }
    }

    /// How leg `leg` is doing at local time `now_ns`.
    pub(crate) fn leg_state(&self, leg: usize, now_ns: i64) -> LegState {
        let l = &self.legs[leg];
        match l.heard {
            None => LegState::Absent,
            Some(at) if now_ns.saturating_sub(at) > self.silent_ns => LegState::Silent,
            Some(_) if self.stopped || l.told => LegState::Disagrees,
            Some(_) => LegState::Active,
        }
    }

    /// Whether two or more legs are [`LegState::Active`] at `now_ns`: a
    /// loss on any one of them would be repaired.
    #[cfg_attr(not(test), allow(dead_code))]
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
        let Some((h, bytes)) = self.usable(packet) else {
            self.legs[leg].counts.unusable += 1;
            self.counts.passed += 1;
            return Offer::Pass;
        };
        let h = self.as_sent(leg, h, bytes);
        let digest = digest(packet);
        let now = arrival_ns;
        let own = self.legs[leg].track.relate(h);
        self.heard(leg, h, now);
        self.legs[leg].held_mark = None;
        if self.legs[leg].guard.1.is_right() {
            self.legs[leg].fits_at = Some(now);
        }
        let l = &mut self.legs[leg];
        l.wrong_run = match l.guard.1.is_wrong() {
            true => l.wrong_run.saturating_add(1),
            false => 0,
        };
        // The first few still go on: the receiver finds it by them, and
        // silences those before.
        if l.wrong_run > WRONG_HANDED_ON && self.in_another_format(leg, now) {
            self.legs[leg].end_run();
            return self.hold(leg, now, Hold::Format);
        }

        let slot = h.sequence as usize & (self.table.len() - 1);
        let held = self.table[slot].holds(h);
        let rel = self.merged.relate(h);
        let back = &mut self.legs[leg].back;
        *back = match self.left {
            Some((last, ..)) if last.ssrc == h.ssrc => (
                back.0.saturating_add(1),
                back.1.saturating_add(h.frames.into()),
            ),
            _ => (0, 0),
        };
        let chosen = self.chosen.take_if(|chosen| *chosen == leg).is_some();
        let another = matches!(rel, Rel::Old(_) | Rel::Disc);
        if another && (chosen || self.comes_back(leg, h, now)) {
            let offer = self.emit(leg, slot, h, Rel::Disc, digest, now);
            self.legs[leg].beside = None;
            self.others_are_beside(leg, h.ssrc);
            (self.left, self.epoch_start) = (None, None);
            (self.restarted_at, self.restarted_by) = (Some(now), Some(leg));
            return offer;
        }
        // Before its own newest: late, repeated, or the stream went back.
        let again = matches!(own, Rel::Behind(_));
        if again {
            let far = |newest| behind(newest, h) > self.window_frames;
            let had = held && self.table[slot].seen_by & (1 << leg) != 0
                || matches!(rel, Rel::Behind(_)) && self.merged.newest.is_some_and(far);
            self.legs[leg].brings_again(h, had);
        } else {
            self.legs[leg].again = None;
        }
        // Behind a stray of its own, which was ahead of its time, a leg
        // brings the stream all the same.
        let again = again && self.legs[leg].again.is_some_and(|(_, run)| run > 0);
        if (held || matches!(rel, Rel::Behind(_))) && self.stepped_back(leg, h, now) {
            return self.follow_back(leg, slot, h, digest, now);
        }
        if held {
            return self.copy(leg, slot, h, digest, again, now);
        }
        self.measure(leg, h, rel, now);
        match rel {
            Rel::Start => {
                self.restarted_by = Some(leg);
                self.emit(leg, slot, h, Rel::Start, digest, now)
            }
            // Continuing the stream within the ring of where it is due
            // goes on at once (G2); further ahead is a jump (G4).
            Rel::Ahead(_) if self.jumps(h, now) && !self.run_followed(leg, h, now) => {
                let offer = self.hold(leg, now, Hold::Jump);
                self.extend_run(leg, h);
                offer
            }
            Rel::Ahead(k) => self.emit(leg, slot, h, Rel::Ahead(k), digest, now),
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
                self.emit(leg, slot, h, Rel::Behind(k), digest, now)
            }
            // A straggler of the old stream (not past its newest) while a
            // leg (this one too) delivers the new one, as the receiver's
            // tracker has it. Once none does, it is a restart back to it.
            // A packet of the old stream not past its newest, or any
            // within the window after a restart was followed: counted and
            // dropped, never followed back, as a single-leg receiver never
            // goes back on such a packet.
            Rel::Old(k) if k <= 0 || self.just_restarted(now) => {
                self.merged.take(Rel::Old(k), h);
                let why = self.elsewhere(h);
                let offer = self.hold(leg, now, why);
                self.legs[leg].end_run();
                offer
            }
            // Another stream (G4, and the stage 4 ruling): under another
            // SSRC or another timestamp base, only after a run of it with
            // no leg bringing the stream between (FOLLOW_AFTER packets
            // and FOLLOW_FLOOR_NS), or at once where two legs agree on it
            // and no leg delivers the stream; under the stream's SSRC,
            // never within the down time after a restart was followed.
            Rel::Old(_) | Rel::Disc => match self.elsewhere(h) {
                why @ (Hold::Ssrc | Hold::Timestamp)
                    if (why == Hold::Timestamp && self.just_restarted(now))
                        || !self.stream_followed(leg, h, why, now) =>
                {
                    let offer = self.hold(leg, now, why);
                    self.extend_run(leg, h);
                    self.legs[leg].held_mark = Some((h.ssrc, base(h), now));
                    offer
                }
                why => {
                    if let (Hold::Ssrc, Some(newest)) = (why, self.merged.newest) {
                        self.left = Some((newest, self.newest_at.unwrap_or(now), now));
                    }
                    let offer = self.emit(leg, slot, h, Rel::Disc, digest, now);
                    // Only a return to the old stream has a past handed on
                    // to keep out; a new stream's earlier packets, held
                    // while it was not followed, are still welcome.
                    // A new stream: its earlier packets, held while it was
                    // not followed, are still welcome. A return to the old
                    // stream on another leg than the one that made the
                    // last restart: the stream it left is not followed
                    // back within the down time either (else two legs,
                    // each on one of two streams under one SSRC, would
                    // hand the stream back and forth on every packet). A
                    // return on that same leg is as one leg alone, which
                    // follows two streams interleaved under one SSRC.
                    let returned = matches!(rel, Rel::Old(_));
                    if !returned {
                        self.epoch_start = None;
                    }
                    if !returned || self.restarted_by != Some(leg) {
                        self.restarted_at = Some(now);
                    }
                    self.restarted_by = Some(leg);
                    offer
                }
            },
        }
    }

    /// The packet's identity and its payload's bytes, if the receiver could
    /// use it.
    fn usable(&self, packet: &[u8]) -> Option<(Head, usize)> {
        let p = RtpPacket::parse(packet).ok()?;
        let frames = self
            .config
            .encoding
            .whole_frames(p.payload.len(), self.config.channels)?;
        if p.header.payload_type != self.config.payload_type || frames > u32::MAX as usize {
            return None;
        }
        let head = Head {
            ssrc: p.header.ssrc,
            sequence: p.header.sequence,
            timestamp: p.header.timestamp,
            frames: frames as u32,
        };
        Some((head, p.payload.len()))
    }

    /// `h` with the frames it was sent with. A sender that changes its
    /// format before its description is here makes steps that never match
    /// the frames read, each a restart to the merger, which would hold most
    /// of them back and hand on one now and then: too few in a row for the
    /// receiver to know them for what they are. Followed by its true
    /// frames, the stream goes on whole, and the receiver silences it.
    fn as_sent(&mut self, leg: usize, h: Head, bytes: usize) -> Head {
        let (ssrc, guard) = &mut self.legs[leg].guard;
        if *ssrc != h.ssrc {
            *ssrc = h.ssrc;
            guard.forget();
        }
        let frames = guard.sent_frames(Heard {
            sequence: h.sequence,
            timestamp: h.timestamp,
            frames: h.frames,
            bytes: bytes as u32,
        });
        Head { frames, ..h }
    }

    /// The leg's own accounting of a usable packet.
    fn heard(&mut self, leg: usize, h: Head, now: i64) {
        let rate = self.config.sample_rate as f64;
        let silent_ns = self.silent_ns;
        let l = &mut self.legs[leg];
        l.counts.packets += 1;
        // A gap that ends a silence, or the interface's absence, is the
        // path's outage, not its loss: booked apart.
        let quiet = l.heard.is_some_and(|at| now.saturating_sub(at) > silent_ns);
        let away = std::mem::take(&mut l.away);
        l.heard = Some(now);
        if let Some((last_ns, last_timestamp)) = l.last_arrival {
            let sent_apart = h.timestamp.wrapping_sub(last_timestamp) as i32 as f64 * 1e9 / rate;
            let deviation = (now.saturating_sub(last_ns) as f64 - sent_apart).abs();
            l.counts.jitter_ns += (deviation - l.counts.jitter_ns) / 16.0;
        }
        l.last_arrival = Some((now, h.timestamp));
        let rel = l.track.relate(h);
        let lost = l.track.lost;
        l.track.take(rel, h);
        let gap = l.track.lost.saturating_sub(lost);
        if gap > 0 && (quiet || away) {
            l.track.lost -= gap;
            if away {
                l.counts.away += gap;
            } else {
                l.counts.silent += gap;
            }
        }
    }

    /// Whether the stream itself went back, as when the clock of a sender
    /// that numbers its packets from it is stepped: leg `leg` has brought a
    /// run ([`FOLLOW_AFTER`] packets, [`FOLLOW_FLOOR_NS`]) of what it brought
    /// before, moving on, and no other leg delivers the stream. A path that is
    /// merely late never does that, nor does one that repeats each packet; and
    /// a packet of the stream on another leg starts the run over.
    fn stepped_back(&self, leg: usize, h: Head, now: i64) -> bool {
        let floor = self.follow_frames.div_ceil(u64::from(h.frames.max(1)));
        let enough = floor.max(u64::from(FOLLOW_AFTER));
        let again = self.legs[leg].again;
        again.is_some_and(|(_, run)| u64::from(run) >= enough) && !self.another_delivers(leg, now)
    }

    /// Follows the stream back ([`Merger::stepped_back`]) as a restart: what
    /// is remembered under its numbers is other audio.
    fn follow_back(&mut self, leg: usize, slot: usize, h: Head, digest: u64, now: i64) -> Offer {
        self.counts.steps_back += 1;
        self.settle();
        self.table.fill(Entry::EMPTY);
        for (other, l) in self.legs.iter_mut().enumerate() {
            l.again = None;
            l.end_run();
            if other == leg {
                l.track.take(Rel::Disc, h);
            } else {
                l.track.restart();
            }
        }
        let offer = self.emit(leg, slot, h, Rel::Disc, digest, now);
        self.epoch_start = None;
        self.restarted_at = Some(now);
        self.restarted_by = Some(leg);
        offer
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
    /// stream is due than the ring: a jump.
    fn jumps(&self, h: Head, now: i64) -> bool {
        let Some((newest, due)) = self.due(now) else {
            return false;
        };
        -behind(newest, h) as i128 * 1_000_000_000
            > due + self.window_frames as i128 * 1_000_000_000
    }

    /// Whether a restart was followed within the window.
    fn just_restarted(&self, now: i64) -> bool {
        self.restarted_at
            .is_some_and(|at| now.saturating_sub(at) <= self.down_ns)
    }

    /// Whether another leg than `leg` delivers the stream (G4).
    fn another_delivers(&self, leg: usize, now: i64) -> bool {
        self.legs
            .iter()
            .enumerate()
            .any(|(j, l)| j != leg && l.delivering(now, self.down_ns))
    }

    /// Whether a packet of leg `leg` that would move the stream to another
    /// SSRC, or jump it beyond the ring, is followed: it ends a run of
    /// [`FOLLOW_AFTER`] such packets on the leg, as a single-leg receiver
    /// needs, and no other leg delivers the stream.
    fn run_followed(&self, leg: usize, h: Head, now: i64) -> bool {
        let l = &self.legs[leg];
        // FOLLOW_AFTER packets, as a single-leg receiver needs, and the
        // time floor on any leg (stage 4 ruling): at short packet times a
        // restart under a new SSRC on one path is taken after 50 ms, where
        // one leg alone takes it after 50 packets.
        l.run + 1 >= FOLLOW_AFTER
            && l.run_frames + h.frames as u64 >= self.follow_frames
            && !self.another_delivers(leg, now)
    }

    /// Whether leg `leg` itself has brought the stream, after any pause:
    /// a new stream under the stream's SSRC on it is then a restart of its
    /// own path's sender, taken as a single-leg receiver would (G4). The
    /// mark is set when the leg hands on or copies a packet of the stream,
    /// and cleared when the leg is said to disagree (held
    /// [`DISAGREE_AFTER_NS`] with nothing agreeing), when its interface
    /// goes away or its group is joined again (its interface back, or
    /// new sources followed), and on reset. Not when the stream follows a
    /// restart: a leg that brought the old stream keeps its mark (G4). A
    /// leg misconfigured or unpaired from the start never has it.
    fn brings(&self, leg: usize) -> bool {
        self.legs[leg].brought.is_some()
    }

    /// `h` of another stream was held back on leg `leg`: its run goes on.
    fn extend_run(&mut self, leg: usize, h: Head) {
        let l = &mut self.legs[leg];
        l.run = l.run.saturating_add(1);
        l.run_frames = l.run_frames.saturating_add(h.frames as u64);
    }

    /// Whether `h`, of another stream than the one played (another SSRC,
    /// or another timestamp base), on leg `leg`, is followed: at the end
    /// of its run ([`Merger::run_followed`]); or at once when no leg, this
    /// one included, delivers the stream and another leg's latest packet,
    /// within the down time, was held back for the same stream. Two legs
    /// that agree on the new stream are a sender restart both paths
    /// bring, not one misconfigured or unpaired sender, so the run is not
    /// waited out. (Its limit: a foreign sender both legs bring, or one
    /// leg bringing both streams, is taken this way once the leg played
    /// has been down for the down time.)
    fn stream_followed(&self, leg: usize, h: Head, why: Hold, now: i64) -> bool {
        // Under the stream's SSRC on a leg whose path brings it, a
        // restart of that path's sender: at once, as a single-leg
        // receiver, unless another leg delivers the stream.
        if why == Hold::Timestamp && self.brings(leg) {
            return !self.another_delivers(leg, now);
        }
        let stranger = self.legs[leg].beside == Some(h.ssrc);
        if !stranger && self.run_followed(leg, h, now) {
            return true;
        }
        let stream = (h.ssrc, base(h));
        let none_delivers = !self.legs.iter().any(|l| l.delivering(now, self.down_ns));
        none_delivers
            && self.legs.iter().enumerate().any(|(j, l)| {
                j != leg
                    && l.held_mark.is_some_and(|(ssrc, b, at)| {
                        (ssrc, b) == stream && now.saturating_sub(at) <= self.down_ns
                    })
            })
    }

    /// Whether leg `leg` brings another format than described, and another
    /// leg, within the down time, the one described under the same SSRC, as
    /// the two paths of a pair do. Under another one it may be a stranger,
    /// which nothing else tells from a pair's right path: the wrong path does
    /// not give way to it, and the receiver is silent.
    fn in_another_format(&self, leg: usize, now: i64) -> bool {
        self.legs[leg].guard.1.is_wrong()
            && self.legs.iter().enumerate().any(|(other, l)| {
                other != leg
                    && l.guard.0 == self.legs[leg].guard.0
                    && l.guard.1.is_right()
                    && l.fits_at
                        .is_some_and(|at| now.saturating_sub(at) <= self.down_ns)
            })
    }

    /// Why `h`, of another stream, is held back.
    fn elsewhere(&self, h: Head) -> Hold {
        match self.merged.newest {
            Some(n) if n.ssrc != h.ssrc => Hold::Ssrc,
            _ => Hold::Timestamp,
        }
    }

    /// The leg's lag behind where the stream is due, a statistic only.
    fn measure(&mut self, leg: usize, h: Head, rel: Rel, now: i64) {
        // Alone, a leg is the stream and lags nothing: its lag is kept
        // as it was behind the others, until one delivers again.
        if !matches!(rel, Rel::Ahead(_) | Rel::Behind(_)) || !self.another_delivers(leg, now) {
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

    /// A copy of a packet already handed on. The copy handed on stands
    /// (G3); one with other bytes is counted, or under
    /// [`Disagreement::Stop`] stops the merge.
    ///
    /// One the leg brings `again` says nothing of its delivering the stream.
    fn copy(
        &mut self,
        leg: usize,
        slot: usize,
        h: Head,
        digest: u64,
        again: bool,
        now: i64,
    ) -> Offer {
        // A copy of the stream as it is: its lag behind where the stream
        // was due is the slower leg's path differential.
        if self.table[slot].epoch == self.epoch {
            self.measure(leg, h, Rel::Behind(0), now);
        }
        let entry = &mut self.table[slot];
        entry.seen_by |= 1 << leg;
        let (first, same, current) = (
            entry.first_by as usize,
            entry.hash == digest,
            entry.epoch == self.epoch,
        );
        self.counts.copies += 1;
        if current && !again {
            self.ends_other_runs(leg, now);
        }
        let l = &mut self.legs[leg];
        l.counts.copies += 1;
        l.end_run();
        if !current {
            l.delivered = None;
        } else if !again {
            l.delivers(now);
        }
        if let Some(newest) = self.merged.newest {
            if current && behind(newest, h) > self.bound_frames {
                l.counts.beyond_bound += 1;
            }
        }
        if first != leg && !same {
            l.counts.payload_differs += 1;
            l.counts.disagreements += 1;
            if self.config.on_disagreement == Disagreement::Stop {
                self.stopped = true;
            }
        }
        Offer::Copy
    }

    /// Leg `leg` brought the stream: every other leg's run of packets
    /// that would move it elsewhere starts over. So another stream is
    /// followed only after [`FOLLOW_AFTER`] of its packets in a row with
    /// no leg bringing the stream between them: a pause or burst loss of
    /// the leg played shorter than that does not move the stream to a
    /// misconfigured or unpaired sender, nor back and forth between two.
    fn ends_other_runs(&mut self, leg: usize, now: i64) {
        self.legs[leg].brought = Some(now);
        for (other, l) in self.legs.iter_mut().enumerate() {
            if other != leg {
                l.end_run();
                l.held_mark = None;
                l.again = None;
            }
        }
    }

    fn stale(&mut self, leg: usize) -> Offer {
        let l = &mut self.legs[leg];
        l.delivered = None;
        l.end_run();
        l.counts.outside_window += 1;
        self.counts.stale += 1;
        Offer::Stale
    }

    /// Whether `slot` may take `h`: not while it holds a packet handed on
    /// in this epoch that the ring could still hold once `h` is handed on
    /// (its head is then `h`, if `h` is ahead of the stream). So a packet
    /// ahead of the stream by more than the table's slack over the ring,
    /// which a leg faster than the one delivering brings when that one
    /// runs later than the class allows, still finds its slot.
    fn free(&self, slot: usize, h: Head) -> bool {
        let e = self.table[slot];
        if e.first_by == EMPTY || e.epoch != self.epoch {
            return true;
        }
        let Some(newest) = self.merged.newest else {
            return true;
        };
        let ahead = h.timestamp.wrapping_sub(newest.timestamp) as i32 > 0;
        let head = if ahead { h } else { newest };
        let late = head.timestamp.wrapping_sub(e.timestamp) as i32 as i64;
        !(0..=self.window_frames).contains(&late)
    }

    /// Held back, not kept: the leg no longer delivers the stream.
    fn hold(&mut self, leg: usize, now: i64, why: Hold) -> Offer {
        let beside = why == Hold::Ssrc && self.another_delivers(leg, now);
        let l = &mut self.legs[leg];
        l.delivered = None;
        l.counts.held_back += 1;
        self.counts.held_back += 1;
        match why {
            Hold::Ssrc => l.counts.ssrc_differs += 1,
            Hold::Timestamp => l.counts.timestamp_differs += 1,
            Hold::Jump => l.counts.jumps_held += 1,
            Hold::Format => l.counts.format_differs += 1,
        }
        let since = *l.differs_since.get_or_insert(now);
        if !l.told && now.saturating_sub(since) >= DISAGREE_AFTER_NS {
            l.told = true;
            l.counts.disagreements += 1;
            // Held a second with nothing agreeing: whatever it brought
            // before, its path no longer carries the stream (re-patched,
            // another sender). A sender restart on it is decided within
            // its run, long before.
            l.brought = None;
        }
        if l.told && beside {
            l.beside = Some(l.guard.0);
        }
        Offer::HeldBack
    }

    fn emit(&mut self, leg: usize, slot: usize, h: Head, rel: Rel, digest: u64, now: i64) -> Offer {
        // A restart begins an epoch, in which the old stream's entries
        // are dead. Otherwise, only a stream that does not hold together
        // in its own numbers finds its slot taken: never hand on what may
        // come again, nor move the stream for it.
        //
        // But for one case: packets smaller than the description said.
        // The table was sized for the described size, so it has fewer
        // slots than the ring holds such packets, and a packet of the
        // stream finds its slot held by one a whole table before it. That one gives way: the table then remembers
        // the newest packets only, as many as it has slots (1,024 at
        // least, the receiver's own tracker's count), and a copy or a
        // repair that comes further behind than that is stale.
        // (So does one before a late packet, a slower leg's repair.)
        let older = (h.timestamp.wrapping_sub(self.table[slot].timestamp) as i32) > 0;
        let smaller = h.frames < self.config.packet_frames && older;
        if !matches!(rel, Rel::Start | Rel::Disc) && !smaller && !self.free(slot, h) {
            if let Rel::Behind(_) = rel {
                self.merged.take(rel, h);
            }
            return self.stale(leg);
        }
        match rel {
            // Nothing came before the first packet: only a restart has a
            // past to keep out. No leg delivers the new stream yet.
            Rel::Start | Rel::Disc => {
                self.new_epoch((rel == Rel::Disc).then_some(h));
                for l in self.legs.iter_mut() {
                    l.delivered = None;
                }
            }
            Rel::Ahead(_) => {
                let moved = self.merged.newest.map_or(0, |n| -behind(n, h) as u64);
                self.advanced += moved;
                if self.advanced >= EPOCH_FRAMES {
                    // The same stream, renumbered: what came before is not
                    // another stream.
                    self.new_epoch(None);
                }
            }
            _ => {}
        }
        self.replace(slot, h, digest, leg);
        let newest = self.merged.newest;
        self.merged.take(rel, h);
        if self.merged.newest != newest {
            self.newest_at = Some(now);
        }
        self.ends_other_runs(leg, now);
        let l = &mut self.legs[leg];
        l.delivers(now);
        if rel == Rel::Disc {
            // One packet of a new stream is not yet a stream delivered.
            l.delivered = None;
        }
        l.counts.first += 1;
        self.counts.first += 1;
        Offer::First
    }

    fn new_epoch(&mut self, start: Option<Head>) {
        self.epoch += 1;
        if self.epoch == u16::MAX {
            self.settle();
            self.table.fill(Entry::EMPTY);
            self.epoch = 0;
        }
        self.epoch_start = start;
        self.advanced = 0;
    }

    fn replace(&mut self, slot: usize, h: Head, digest: u64, leg: usize) {
        self.settle_slot(slot);
        self.table[slot] = Entry {
            hash: digest,
            ssrc: h.ssrc,
            timestamp: h.timestamp,
            sequence: h.sequence,
            epoch: self.epoch,
            seen_by: 1 << leg,
            flags: 0,
            first_by: leg as u8,
        };
    }

    fn settle_slot(&mut self, slot: usize) {
        let e = &mut self.table[slot];
        if e.first_by == EMPTY || e.flags & SETTLED != 0 {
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

/// A sender that numbers its packets from its clock sends numbers it sent
/// before once that clock steps back.
#[cfg(test)]
mod step_back {
    use super::*;
    use crate::receiver::{Receiver, ReceiverConfig};
    use crate::ring::ChannelSet;
    use crate::sender::Packetizer;

    const RING: usize = 32_768;
    /// Packets of 1 ms before the step.
    const BEFORE: usize = 2_000;

    fn merger() -> Merger {
        Merger::new(MergeConfig {
            legs: 2,
            class: ReceiverClass::A,
            hbr: false,
            sample_rate: 48_000,
            payload_type: 97,
            encoding: Encoding::L24,
            channels: 1,
            packet_frames: 48,
            ring_frames: RING,
            on_disagreement: Disagreement::FirstWins,
        })
    }

    /// The packet at `place`, by its full count.
    fn packet(place: i64, number: i64, level: f32) -> Vec<u8> {
        let mut out = Vec::new();
        Packetizer::new(97, Encoding::L24, 1, 0x1234, number as u16).packet(
            (place * 48) as u32,
            &[level; 48],
            &mut out,
        );
        out
    }

    /// Two paths `apart` ms from each other bring a stream whose clock steps
    /// back by `back` ms: for how many ms of the 3 s after it the new audio
    /// isn't there, read 10 ms behind the sender.
    fn silent_ms(back: i64, apart: usize, numbered: bool) -> usize {
        let mut m = merger();
        let mut receiver = Receiver::new(ReceiverConfig {
            payload_type: 97,
            encoding: Encoding::L24,
            channels: 1,
            sample_rate: 48_000,
            capacity_frames: RING,
            used: ChannelSet::ALL,
        });
        let mut reader = receiver.reader();
        let place = |i: usize| 100_000_000 + i as i64 - if i >= BEFORE { back } else { 0 };
        let made: Vec<Vec<u8>> = (0..BEFORE + 3_000)
            .map(|i| {
                let number = if numbered { place(i) } else { i as i64 };
                packet(place(i), number, if i >= BEFORE { 0.5 } else { 0.25 })
            })
            .collect();
        let mut silent = 0;
        for i in 0..made.len() {
            let now = i as i64 * 1_000_000;
            for (leg, late) in [(0, 0), (1, apart)] {
                let Some(at) = i.checked_sub(late) else {
                    continue;
                };
                let now = now + leg as i64 * 100_000;
                if m.offer(leg, &made[at], now) == Offer::First {
                    receiver.push(&made[at], now, None).unwrap();
                }
            }
            if i >= BEFORE + 10 {
                let mut out = [0f32; 48];
                reader.read((place(i - 10) * 48) as u32, &mut out);
                silent += usize::from(out != [0.5; 48]);
            }
        }
        silent
    }

    #[test]
    fn a_step_back_is_followed_however_far_it_goes() {
        for back in [
            120, 300, 700, 1_000, 2_000, 15_000, 60_000, 3_600_000, 40_000_000, 50_000_000,
        ] {
            for apart in [0, 3] {
                let ms = silent_ms(back, apart, true);
                println!("measured: a step back of {back} ms, paths {apart} ms apart: {ms} ms");
                // The run of 50, and in the receiver another where it goes
                // back further than its buffer.
                assert!(ms <= 120, "{back} ms back, {apart} apart: {ms}");
                assert!(silent_ms(back, apart, false) <= 60, "{back}, not numbered");
            }
        }
    }

    /// A path that repeats what it brought is never followed while another
    /// brings the stream, nor for less than a run without it, nor when it
    /// repeats without moving on.
    #[test]
    fn packets_brought_again_are_followed_only_alone_and_after_a_run() {
        for back in [100, 1_500] {
            let mut m = merger();
            let stream = |i: usize| packet(100_000 + i as i64, i as i64, 0.25);
            let mut now = 0;
            for i in 0..3_000 {
                now = i as i64 * 1_000_000;
                assert_eq!(m.offer(0, &stream(i), now), Offer::First);
                assert_eq!(m.offer(1, &stream(i), now), Offer::Copy);
            }
            let dropped = |offer| matches!(offer, Offer::Stale | Offer::Copy);
            let old = 3_000 - back;
            // The first goes on; the second repeats a second of what it had.
            for i in 0..90 {
                now += 1_000_000;
                assert!(dropped(m.offer(1, &stream(old + i), now)));
                assert_eq!(m.offer(0, &stream(3_000 + i), now), Offer::First);
            }
            // The first is silent but for one packet after 40 ms.
            for i in 0..40 {
                now += 1_000_000;
                assert!(dropped(m.offer(1, &stream(old + i), now)));
            }
            assert_eq!(m.offer(0, &stream(3_130), now), Offer::First);
            // One old packet over and over says nothing.
            for _ in 0..200 {
                now += 1_000_000;
                assert!(dropped(m.offer(1, &stream(old), now)));
            }
            let first = (0..80).find(|i| {
                now += 1_000_000;
                !dropped(m.offer(1, &stream(old + 1 + i), now))
            });
            assert_eq!(first, Some(FOLLOW_AFTER as usize - 2), "{back} back");
            assert_eq!(m.counts().restarts, 1);
        }
    }

    /// A stray far ahead on the slower path, held back, is that path's own
    /// newest from then on: it brings the stream all the same, and protects
    /// it as before.
    #[test]
    fn a_stray_ahead_takes_no_path_from_the_stream() {
        let mut m = merger();
        let stream = |i: i64| packet(50_000 + i, 50_000 + i, 0.25);
        for i in 0..4_000 {
            let now = i * 1_000_000;
            assert_eq!(m.offer(0, &stream(i), now), Offer::First);
            assert_eq!(m.offer(1, &stream(i), now + 300_000), Offer::Copy);
            if i == 1_000 || i == 2_500 {
                let stray = packet(90_000, 90_000, 0.9);
                assert_eq!(m.offer(1, &stray, now + 400_000), Offer::HeldBack);
            }
            if i > 1_100 {
                assert!(m.protected(now + 500_000), "{i}");
            }
        }
        // One with other numbers on the faster path is held while the slower
        // brings the stream.
        let other = packet(777, 12_345, 0.9);
        assert_eq!(m.offer(0, &other, 3_999_600_000), Offer::HeldBack);
        assert_eq!(m.counts().restarts, 0);
    }

    /// Short packets, some of them swapped with the next, as switches do:
    /// the step is followed all the same.
    #[test]
    fn a_step_back_is_followed_with_packets_out_of_order() {
        for (frames, swapped) in [(6i64, 2u64), (6, 10), (48, 10)] {
            let mut m = Merger::new(MergeConfig {
                packet_frames: frames as u32,
                ..merger().config
            });
            let mut x = 0x9e37_79b9_7f4a_7c15u64;
            let mut dice = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 9) % n
            };
            let in_a_ms = 48 / frames;
            let step = 2_000 * in_a_ms;
            let mut arrivals = Vec::new();
            for leg in 0..2 {
                for i in 0..2 * step {
                    let late = if dice(100) < swapped { 3 } else { 0 };
                    arrivals.push((2 * i + late, leg, i));
                }
            }
            arrivals.sort_unstable();
            let mut got = vec![false; 2 * step as usize];
            for (at, leg, i) in arrivals {
                let back = if i >= step { 5_000 * in_a_ms } else { 0 };
                let place = 10_000_000 + i - back;
                let mut made = Vec::new();
                Packetizer::new(97, Encoding::L24, 1, 7, place as u16).packet(
                    (place * frames) as u32,
                    &vec![if back > 0 { 0.5 } else { 0.25 }; frames as usize],
                    &mut made,
                );
                let now = at * 500_000 / in_a_ms + leg as i64;
                got[i as usize] |= m.offer(leg, &made, now) == Offer::First;
            }
            let missing = got[step as usize..].iter().filter(|g| !**g).count() as i64 / in_a_ms;
            println!("measured: {frames} frames, {swapped} % swapped: {missing} ms");
            assert!(missing < 130, "{frames} frames, {swapped} %: {missing} ms");
        }
    }

    /// A path that lost packets, before the step and after it, is no reason
    /// to stay behind.
    #[test]
    fn a_step_back_is_followed_with_losses_on_both_paths() {
        let mut m = merger();
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut lost = |percent: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 9) % 100 < percent
        };
        for back in [400i64, 5_000] {
            let mut silent = 0;
            for i in 0..4_000i64 {
                let place = 200_000 + back * 10 + i - if i >= 2_000 { back } else { 0 };
                let made = packet(place, place, if i >= 2_000 { 0.5 } else { 0.25 });
                let mut got = false;
                for leg in 0..2 {
                    if !lost(5) {
                        let now = back * 1_000_000_000 + i * 1_000_000;
                        got |= m.offer(leg, &made, now) == Offer::First;
                    }
                }
                silent += usize::from(i >= 2_000 && !got);
            }
            println!("measured: {back} ms back, 5 % lost on each path: {silent} of 2000 missing");
            assert!(silent < 130, "{back}: {silent}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::{Receiver, ReceiverConfig};
    use crate::send_session::tests::counting::{COUNTING, EVENTS};
    use crate::sender::Packetizer;
    use anyway_stream_proto::rtp::{RtpHeader, HEADER_LEN};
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
            encoding: Encoding::L24,
            channels: CH,
            packet_frames: frames,
            ring_frames: RING,
            on_disagreement: Disagreement::FirstWins,
        }
    }

    /// L20 with 3 channels is 60 bits a frame: an odd number of frames
    /// leaves the last byte half used (RFC 3190 clause 4). The merger takes
    /// exactly the lengths the receiver takes ([`Encoding::whole_frames`]),
    /// and refuses a stray byte.
    #[test]
    fn l20_with_three_channels_and_odd_frame_counts_is_usable() {
        let m = Merger::new(MergeConfig {
            encoding: Encoding::L20,
            channels: 3,
            ..config(ReceiverClass::A, false, 48)
        });
        let packet = |payload: usize| {
            let mut buf = vec![0u8; HEADER_LEN + payload];
            RtpHeader {
                marker: false,
                payload_type: PT,
                sequence: 1,
                timestamp: 2,
                ssrc: 3,
            }
            .write(&mut buf);
            buf
        };
        let frames = |payload| m.usable(&packet(payload)).map(|(h, _)| h.frames);
        // 1, 3 and 47 frames: 8, 23 and 353 bytes, the last half used.
        assert_eq!(frames(8), Some(1));
        assert_eq!(frames(23), Some(3));
        assert_eq!(frames(353), Some(47));
        assert_eq!(frames(15), Some(2));
        assert_eq!(frames(360), Some(48));
        for stray in [7, 9, 16, 24, 354, 361, 0] {
            assert_eq!(frames(stray), None, "{stray} bytes");
        }
        for payload in 0..1_440 {
            assert_eq!(
                frames(payload).map(|f| f as usize),
                Encoding::L20.whole_frames(payload, 3),
                "{payload} bytes"
            );
        }
    }

    fn packet_ns(frames: u32) -> i64 {
        frames as i64 * 1_000_000_000 / RATE as i64
    }

    /// System review 2026-12-22, second pass, I1. The description's
    /// packet size is what the sender wrote, not what it sends: a 44.1 kHz
    /// sender of 48-sample packets (AES67-2023 7.2.1) whose description
    /// reads as 44, or any sender whose packets are another size than
    /// its `ptime`. One leg plays such a stream (the receiver takes any
    /// whole number of frames), so two legs must: every packet either leg
    /// brings is handed on once, as when the sizes agree.
    #[test]
    fn packets_of_another_size_than_described_merge_as_on_one_leg() {
        for (rate, described, sent) in [
            (48_000, 48, 48),
            (44_100, 44, 48),
            (48_000, 48, 96),
            (48_000, 48, 6),
            (48_000, 48, 47),
            (48_000, 6, 48),
        ] {
            let case = format!("{described} described, {sent} sent at {rate} Hz");
            let mut m = Merger::new(MergeConfig {
                sample_rate: rate,
                ..config(ReceiverClass::A, false, described)
            });
            let n = 2_000;
            let packets = stream(7, 65_000, u32::MAX - 20_000, sent, n);
            let ns = sent as i64 * 1_000_000_000 / rate as i64;
            // Leg 1 runs 3 ms behind; each leg loses its own tenth.
            let mut arrivals: Vec<(i64, usize, usize)> = (0..2)
                .flat_map(|leg| (0..n).map(move |i| (leg, i)))
                .filter(|&(leg, i)| i % 10 != 3 + 4 * leg)
                .map(|(leg, i)| (i as i64 * ns + [0, 3 * MS][leg], leg, i))
                .collect();
            arrivals.sort();
            let results = feed(&mut m, [&packets, &packets], &arrivals);
            let mut first = firsts(&results);
            first.sort_by_key(|&(_, i)| i);
            let got: Vec<usize> = first.iter().map(|&(_, i)| i).collect();
            let missing: Vec<usize> = (0..n).filter(|i| !got.contains(i)).collect();
            assert_eq!(missing, Vec::<usize>::new(), "{case}: {:?}", m.counts());
            assert_eq!(got.len(), n, "{case}");
            let counts = m.counts();
            assert_eq!(
                (counts.first, counts.restarts, counts.held_back, counts.lost),
                (n as u64, 0, 0, 0),
                "{case}: {counts:?}"
            );
        }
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

    #[test]
    fn a_slower_legs_lag_is_its_path_differential() {
        let n = 2_000;
        let packets = stream(3, 0, 0, 48, n);
        for delay in [0, 2, 9, 15] {
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let arrivals = schedule(n, 48, [0, delay * MS], |_, _| true);
            feed(&mut m, [&packets, &packets], &arrivals);
            let (fast, slow) = (m.leg_counts(0).lag_ns, m.leg_counts(1).lag_ns);
            assert!(fast.abs() < 0.1 * MS as f64, "{delay}: {fast}");
            assert!(
                (slow - (delay * MS) as f64).abs() < 0.1 * MS as f64,
                "{delay}: {slow}"
            );
        }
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
        // Its three seconds away are its silence, not its loss.
        assert_eq!(m.leg_counts(0).lost, 0);
        assert_eq!(m.leg_counts(0).silent, 3000);
        assert_eq!(m.leg_counts(0).away, 0);
    }

    #[test]
    fn a_gap_that_ends_a_silence_is_booked_apart_from_loss() {
        let n = 400;
        let packets = stream(5, 10, 0, 48, n);
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        // Leg 0 loses 3 packets (3 ms: loss), then 100 (silence), then,
        // its interface away, 60 more.
        let arrivals = schedule(n, 48, [0, MS], |leg, i| {
            leg == 1
                || !((50..53).contains(&i) || (100..200).contains(&i) || (250..310).contains(&i))
        });
        for &(at, leg, i) in &arrivals {
            if leg == 0 && i == 249 {
                m.offer(leg, &packets[i], at);
                m.note_away(0);
                continue;
            }
            m.offer(leg, &packets[i], at);
        }
        let c = m.leg_counts(0);
        assert_eq!((c.lost, c.silent, c.away), (3, 100, 60));
        assert_eq!(m.leg_counts(1).lost, 0);
        assert_eq!(m.counts().lost, 0);
        assert_eq!(m.last_heard(0), Some((n as i64 - 1) * MS));
    }

    /// Legs whose streams differ: `ahead` is a millisecond ahead of the
    /// other leg, and the primary stops at packet 2000.
    fn disagreeing(
        leg1: &[Vec<u8>],
        leg0: &[Vec<u8>],
        ahead: usize,
    ) -> (Merger, Vec<(usize, usize, Offer)>) {
        let n = leg0.len();
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        let mut delay = [MS, MS];
        delay[ahead] = 0;
        let arrivals = schedule(n, 48, delay, |leg, i| leg == 1 || i < 2000);
        let mut results = Vec::new();
        for &(at, leg, i) in &arrivals {
            let packet = if leg == 0 { &leg0[i] } else { &leg1[i] };
            results.push((leg, i, m.offer(leg, packet, at)));
            if (leg, i) == (1, 1500) {
                assert_eq!(m.leg_state(1 - ahead, at), LegState::Disagrees);
                assert_eq!(m.leg_state(ahead, at), LegState::Active);
                assert!(!m.protected(at));
            }
        }
        (m, results)
    }

    // Property 6: another SSRC, and another timestamp base, on leg 1.
    #[test]
    fn a_leg_with_another_stream_is_held_back_while_the_first_delivers() {
        let n = 3000;
        let primary = stream(1, 500, 0, 48, n);
        for (what, other) in [
            ("ssrc", stream(2, 500, 0, 48, n)),
            ("timestamp", stream(1, 500, 12_345, 48, n)),
        ] {
            // Leg 1 first: its stream throughout; the primary held.
            let (m, results) = disagreeing(&other, &primary, 1);
            let expected: Vec<_> = (0..n).map(|i| (1, i)).collect();
            assert_eq!(firsts(&results), expected, "{what}");
            let c = m.leg_counts(0);
            assert_eq!((c.held_back, c.disagreements), (2000, 1), "{what}");
            assert_eq!(m.counts().restarts, 0, "{what}");
            // The primary first: its stream, then leg 1's (leg 1's packet
            // i comes at i + 1 ms, the primary's last at 1999 ms). Under
            // another SSRC, heard beside the stream for two seconds, never.
            // Leg 1 never brought the stream, so under another
            // base (stage 4 rulings) at the FOLLOW_AFTER-th packet
            // (50 ms of 1 ms packets, the time floor too) of a run that
            // starts over at each packet the primary hands on: its last
            // comes just before leg 1's 1998.
            let (m, results) = disagreeing(&other, &primary, 0);
            let from = match what {
                "ssrc" => n,
                _ => 1998 + FOLLOW_AFTER as usize - 1,
            };
            let mut expected: Vec<_> = (0..2000).map(|i| (0, i)).collect();
            expected.extend((from..n).map(|i| (1, i)));
            assert_eq!(firsts(&results), expected, "{what}");
            let c = m.leg_counts(1);
            assert_eq!(c.held_back, from as u64, "{what}");
            let (ssrc, timestamp) = if what == "ssrc" {
                (from as u64, 0)
            } else {
                (0, from as u64)
            };
            assert_eq!(
                (c.ssrc_differs, c.timestamp_differs),
                (ssrc, timestamp),
                "{what}"
            );
            assert_eq!(c.disagreements, 1, "{what}");
            assert_eq!(m.counts().restarts, u64::from(from < n), "{what}");
        }
    }

    // Property 6: other bytes under the same header (here a longer
    // payload) on some of leg 1's copies.
    #[test]
    fn copies_with_other_bytes_are_counted_and_the_first_wins() {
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
            assert_eq!(m.counts().held_back, 0);
            // Counted on the leg whose copy came second.
            let second = if leg1_delay > 0 { 1 } else { 0 };
            let c = m.leg_counts(second);
            assert_eq!((c.payload_differs, c.disagreements), (differing, differing));
            for (i, bytes) in &out {
                let first = if leg1_delay > 0 { &primary } else { &other };
                assert_eq!(bytes, &first[*i], "packet {i}, delay {leg1_delay}");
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
                used: crate::ring::ChannelSet::ALL,
            })
        };
        // What one leg alone plays: the new SSRC from its 50th packet.
        let mut one = receiver();
        let alone: Vec<usize> = (0..n)
            .filter(|&i| {
                one.push(&packets[i], i as i64 * MS, None)
                    .unwrap()
                    .is_some()
            })
            .collect();
        assert_eq!(alone.len(), n - (FOLLOW_AFTER as usize - 1));
        for delay in [[0, 0], [3 * MS, 0], [0, 3 * MS]] {
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let arrivals = schedule(n, 48, delay, |_, _| true);
            let results = feed(&mut m, [&packets, &packets], &arrivals);
            let got = indices(&firsts(&results));
            let mut sorted = got.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), got.len(), "{delay:?}: twice");
            // Never worse than one leg.
            assert!(
                alone.iter().all(|i| sorted.binary_search(i).is_ok()),
                "{delay:?}"
            );
            // The old stream ends before the new begins.
            let first_new = got.iter().position(|&i| i >= 1000).unwrap();
            assert!(got[first_new..].iter().all(|&i| i >= 1000));
            assert_eq!(m.counts().restarts, 1);
            for leg in 0..2 {
                assert_eq!(m.leg_counts(leg).ssrc_changes, 1);
            }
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
                Disagreement::FirstWins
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

    // Review item 1: a crafted packet beyond the ring ahead of the stream
    // is held while the other leg delivers it (G4). One within the ring is
    // not (the residual of a lying leg).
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

    // A gap in the sender's stream both legs share is no jump: where the
    // stream is due moves on in real time since its newest packet (G2),
    // so nothing is held, whether or not the other leg is heard.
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

    // G3: the first copy to arrive wins; nothing is held for a difference.
    #[test]
    fn a_leg_alternating_good_and_bad_copies_wins_each_it_brings_first() {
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
        for policy in [Disagreement::FirstWins, Disagreement::Stop] {
            // Leg 1 leads by a millisecond, so its copy is always first.
            let mut m = Merger::new(MergeConfig {
                on_disagreement: policy,
                ..config(ReceiverClass::A, false, 48)
            });
            let arrivals = schedule(n, 48, [MS, 0], |_, _| true);
            let mut out = Vec::new();
            for &(at, leg, i) in &arrivals {
                let packet = if leg == 0 { &primary[i] } else { &other[i] };
                if m.offer(leg, packet, at) == Offer::First {
                    out.push((i, leg, packet.clone()));
                }
            }
            let bad_out: Vec<usize> = out
                .iter()
                .filter(|o| o.2 != primary[o.0])
                .map(|o| o.0)
                .collect();
            if policy == Disagreement::Stop {
                // The first stray goes on before anything can know; the
                // primary's copy of it stops the merge.
                assert_eq!(bad_out, vec![101]);
                assert_eq!(out.len(), 102);
                assert!(m.stopped());
                continue;
            }
            assert_eq!(bad_out, (0..n).filter(|&i| bad(i)).collect::<Vec<_>>());
            assert!(out.iter().all(|o| o.1 == 1), "leg 1 always first");
            assert_eq!(m.counts().held_back, 0);
            // Each true copy that came second is counted on its leg.
            let c = m.leg_counts(0);
            assert_eq!((c.payload_differs, c.disagreements), (150, 150));
            let end = arrivals.last().unwrap().0;
            assert_eq!(m.leg_state(0, end), LegState::Active);
            assert_eq!(m.leg_state(1, end), LegState::Active);
        }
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
                used: crate::ring::ChannelSet::ALL,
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

    // Review item 4, as the final review has it: no worse than one leg.
    #[test]
    fn two_streams_under_one_ssrc_on_one_leg_play_as_on_one_leg() {
        // One leg alone with two streams under one SSRC, interleaved: the
        // first change is followed, as a single-leg receiver follows a
        // restart under its sender's SSRC; the old stream's packets after
        // it are dropped, as that receiver drops them. Every packet it
        // plays is handed on, once.
        let a = stream(1, 10, 0, 48, 120);
        let b = stream(1, 30_000, 9_000_000, 48, 40);
        let mut m = Merger::new(config(ReceiverClass::A, false, 48));
        let mut leg = Vec::new();
        leg.extend(&a[..100]);
        for i in 0..20 {
            leg.push(&b[i]);
            leg.push(&a[100 + i]);
        }
        let receiver = || {
            Receiver::new(ReceiverConfig {
                payload_type: PT,
                encoding: Encoding::L24,
                channels: CH,
                sample_rate: RATE,
                capacity_frames: RING,
                used: crate::ring::ChannelSet::ALL,
            })
        };
        let mut alone = receiver();
        let mut out = std::collections::HashSet::new();
        for (k, p) in leg.iter().enumerate() {
            let at = k as i64 * MS;
            let one = alone.push(p, at, None).unwrap();
            if m.offer(0, p, at) == Offer::First {
                assert!(out.insert(k), "{k} twice");
            }
            assert!(one.is_none() || out.contains(&k), "{k}: one leg plays it");
        }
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
            // Never worse than one leg: every packet a single-leg receiver
            // on either leg plays is handed on.
            for leg in [on_time, late] {
                let mut r = Receiver::new(ReceiverConfig {
                    payload_type: PT,
                    encoding: Encoding::L24,
                    channels: CH,
                    sample_rate: RATE,
                    capacity_frames: RING,
                    used: crate::ring::ChannelSet::ALL,
                });
                let missed: Vec<usize> = arrivals
                    .iter()
                    .filter(|a| a.1 == leg)
                    .filter(|&&(at, _, i)| r.push(packet(i), at, None).unwrap().is_some())
                    .map(|a| a.2)
                    .filter(|&i| out[i] != 1)
                    .collect();
                assert!(
                    missed.is_empty(),
                    "on time {on_time}, leg {leg}: {missed:?}"
                );
            }
        }
    }

    /// The stream is opened by whichever leg delivers first. A foreign
    /// SSRC on the primary, otherwise absent, is counted and ignored while
    /// leg 1 delivers the stream; once leg 1 stops, it is followed at the
    /// [`FOLLOW_AFTER`]-th of its packets since leg 1's last (G4, and the
    /// stage 4 ruling: the run starts over each time leg 1 brings the
    /// stream).
    #[test]
    fn a_foreign_ssrc_on_an_absent_leg_never_displaces_the_stream_delivered() {
        let frames = 48;
        let s = stream(0x10, 1, 0, frames, 40);
        let other = stream(0x20, 900, 7000, frames, 120);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        for (i, p) in s.iter().enumerate() {
            let at = i as i64 * MS;
            assert_eq!(m.offer(1, p, at), Offer::First, "{i}");
            assert_eq!(m.offer(0, &other[i], at + MS / 2), Offer::HeldBack, "{i}");
        }
        let c = m.leg_counts(0);
        assert_eq!((c.ssrc_differs, c.first), (40, 0));
        // Leg 1 stops: leg 0's stream is followed once its run is done.
        let mut followed = None;
        for (i, p) in other.iter().enumerate().skip(40) {
            let at = i as i64 * MS + MS / 2;
            if m.offer(0, p, at) == Offer::First && followed.is_none() {
                followed = Some(at - 39 * MS);
            }
        }
        // Leg 1's last packet came at 39 ms, so leg 0's run starts over
        // with its packet 39 (39.5 ms): the 50th, packet 88, at 88.5 ms.
        assert_eq!(followed, Some((FOLLOW_AFTER as i64 - 1) * MS + MS / 2));
    }

    /// Two legs on two streams from the start: the first to arrive is
    /// followed, the other held, and after [`DISAGREE_AFTER_NS`] counted
    /// and said to disagree. Either policy: Stop is for bytes.
    #[test]
    fn two_legs_on_two_streams_follow_the_first() {
        let frames = 48;
        let x = stream(0x20, 500, 9000, frames, 1500);
        let y = stream(0x30, 900, 7000, frames, 1500);
        for policy in [Disagreement::FirstWins, Disagreement::Stop] {
            for leader in [0, 1] {
                let what = format!("{policy:?}, leg {leader} first");
                let mut m = Merger::new(MergeConfig {
                    on_disagreement: policy,
                    ..config(ReceiverClass::A, false, frames)
                });
                for i in 0..1500 {
                    let at = i as i64 * MS;
                    assert_eq!(m.offer(leader, &x[i], at), Offer::First, "{what}");
                    let o = m.offer(1 - leader, &y[i], at + MS / 4);
                    assert_eq!(o, Offer::HeldBack, "{what}");
                }
                let end = 1500 * MS;
                assert_eq!(m.leg_state(leader, end), LegState::Active, "{what}");
                assert_eq!(m.leg_state(1 - leader, end), LegState::Disagrees, "{what}");
                assert_eq!(m.leg_counts(1 - leader).disagreements, 1, "{what}");
                assert!(!m.stopped(), "{what}");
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
            Disagreement::FirstWins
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

    /// The reference: G2 to G4, and the Stop policy's bound, judged from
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
        let down = DOWN_PACKETS * p;
        let stop = sc.config.on_disagreement == Disagreement::Stop;
        // The honest leg as the reference sees it: its latest packet, if
        // the merger took it as of the stream (which, and when).
        let mut h_delivered: Option<(u8, i64)> = None;
        let mut h_last_in = [None::<i64>; 2];
        let mut h_newest = [None::<(i64, i64)>; 2];
        let mut h_stream: Option<u8> = None;
        let mut a_last_in = [None::<i64>; 3];
        // Who handed each (stream, index) on, with true bytes or not.
        let mut out: HashMap<(u8, i64), (usize, bool, u64, u64)> = HashMap::new();
        let mut merged_stream: Option<u8> = None;
        // An exemption, inherent under the ruling (see its uses).
        let mut taken = false;
        let mut max_out: HashMap<u8, i64> = HashMap::new();
        let mut lies_out_after_stop = 0;
        // Lies handed on that the honest copy then met.
        let mut met = 0u64;
        let mut restart_waits = 0u64;
        let mut stop_at: Option<i64> = None;
        for (at, leg, bytes, t) in &sc.arrivals {
            let at = *at;
            let leg = *leg;
            // The honest leg does not deliver the stream (G4).
            let h_quiet =
                h_delivered.is_none_or(|(s, l)| Some(s) != merged_stream || at - l > down - 2 * p);
            let was_stopped = m.stopped();
            let merged_before = merged_stream;
            let back_before = m.counts().steps_back;
            let offer = m.offer(leg, bytes, at);
            if was_stopped {
                assert_eq!(offer, Offer::Stopped, "{what}");
            }
            if m.stopped() && stop_at.is_none() {
                stop_at = Some(at);
            }
            let key = (t.stream, t.index);
            let advances = max_out.get(&t.stream).is_none_or(|&top| t.index > top);
            // A First of another stream than the last handed on moves the
            // stream there (G4).
            let elsewhere = merged_stream.is_some_and(|s| s != t.stream);
            // So does following it back in its own numbers.
            let went_back = m.counts().steps_back > back_before;
            let moves = offer == Offer::First && (elsewhere || went_back);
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
                // Nor once the stream was followed back, as after a leg
                // that ran ahead and then, alone, brings what is due.
                let (restarts, back) = (m.counts().restarts, m.counts().steps_back);
                if let Some(&(_, _, before, back_before)) = out.get(&key) {
                    let known = restarts < before + 2 && back == back_before;
                    assert!(!known, "{what}: {t:?} twice");
                }
                out.insert(key, (leg, t.honest, restarts, back));
                if leg == a && !t.honest {
                    if stop_at.is_some() {
                        lies_out_after_stop += 1;
                    }
                    if h_quiet || taken {
                        // G4 gives the stream to a leg when the other does
                        // not deliver it: what it then does is its own, and
                        // the honest leg coming back to a stream moved on
                        // past the ring is out of the class.
                        taken = true;
                    } else if Some(t.stream) == h_stream
                        && h_last_in[t.stream as usize].is_some_and(|l| at - l < silent - 2 * p)
                    {
                        // Moving to the stream the honest leg carries is
                        // its confirmation (G4). How far ahead a lie
                        // carries it is no longer bounded: chained steps
                        // are the residual of a lying leg.
                    } else if moves {
                        panic!("{what}: {t:?} taken while the honest leg is heard");
                    }
                }
            }
            if leg == h && matches!(offer, Offer::Stale | Offer::HeldBack) {
                // G2: the honest leg is not made late or held by the other
                // alone. Inherent exemptions: the stream was taken while
                // the honest leg did not deliver it (G4); a restart the
                // honest leg brings waits while the other delivers the old
                // stream (G4: a lying leg need never follow), and under a
                // new SSRC for 50 packets in a row, as on one leg. And by
                // design: the stream before the sender's restart, once the
                // restart was handed on, is the old stream (dropped, as the
                // receiver's tracker drops it); a packet beyond the ring
                // ahead of the stream the other leg delivers (G4).
                let old = t.stream == 0 && merged_before == Some(1);
                let waits = t.stream == 1 && merged_before != Some(1);
                if waits && !taken && offer == Offer::HeldBack {
                    restart_waits += 1;
                }
                // The residual of a lying leg: chained steps carried the
                // stream ahead past the ring, so the honest packet is
                // stale.
                let carried = offer == Offer::Stale
                    && max_out
                        .get(&t.stream)
                        .is_some_and(|&top| (top - t.index) * frames > RING as i64 - frames);
                let ahead = offer == Offer::HeldBack
                    && max_out
                        .get(&t.stream)
                        .is_some_and(|&top| (t.index - top) * frames > RING as i64 - frames);
                assert!(
                    taken || waits || old || carried || ahead,
                    "{what}: honest {t:?} {offer:?} at {at}"
                );
            }
            if leg == h && offer == Offer::Copy {
                if let Some(&(first, true_bytes, ..)) = out.get(&key) {
                    if first == a && !true_bytes {
                        met += 1;
                        // The first differing copy stops the merge.
                        assert!(!stop || m.stopped(), "{what}: a lie met, not stopped");
                    }
                }
            }
            if leg == h {
                h_delivered = matches!(offer, Offer::First | Offer::Copy).then_some((t.stream, at));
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
            // G3: a lie the honest copy met is counted, and said, of the
            // honest leg (its copy came second).
            assert!(m.leg_counts(h).payload_differs >= met, "{what}");
            assert!(m.leg_counts(h).disagreements >= met, "{what}");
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
        for seed in crate::seeds::seeds(0, 1_000) {
            check_attack(seed);
        }
    }

    // The same, longer: `cargo test -p anyway-stream -- --ignored`.
    #[test]
    #[ignore]
    fn the_merger_keeps_its_guarantees_against_a_lying_leg_soak() {
        for seed in crate::seeds::seeds(0, 20_000) {
            check_attack(seed);
        }
    }

    /// A healthy leg's arrivals stall for 2 ms (16 packets of 125 µs, a
    /// burst loss or a scheduler stall) while the other leg brings one
    /// stray: a foreign SSRC, or the stream's SSRC far ahead. The stray is
    /// counted and ignored, and every packet of the healthy leg goes on,
    /// as a single-leg receiver on it would play them.
    #[test]
    fn a_lone_stray_during_a_short_stall_of_the_other_leg_is_ignored() {
        let frames = 6;
        let p = packet_ns(frames);
        let s = stream(0x10, 1, 0, frames, 400);
        let foreign = stream(0x20, 900, 7000, frames, 1);
        let ahead = stream(0x10, 1 + 10_000, 10_000 * frames, frames, 1);
        for stray in [&foreign[0], &ahead[0]] {
            for stray_leg in [0, 1] {
                let healthy = 1 - stray_leg;
                let mut m = Merger::new(config(ReceiverClass::A, false, frames));
                let mut out = Vec::new();
                for (i, packet) in s.iter().enumerate().take(200) {
                    // The healthy leg stalls over packets 100..116, which
                    // come together at the end of the stall.
                    let at = if (100..116).contains(&i) {
                        116 * p
                    } else {
                        i as i64 * p
                    };
                    if i == 100 {
                        let o = m.offer(stray_leg, stray, 110 * p);
                        assert_ne!(o, Offer::First, "stray from leg {stray_leg}");
                    }
                    if m.offer(healthy, packet, at) == Offer::First {
                        out.push(i);
                    }
                }
                assert_eq!(out, (0..200).collect::<Vec<_>>(), "leg {stray_leg}");
            }
        }
    }

    /// The closing review's trace: the sender restarts under its SSRC. The
    /// fast leg lost the old stream's last packet and brings the new one
    /// while the slow leg (2 ms behind) still delivers the old: held. The
    /// slow leg's first new packet is followed; then its copy of the old
    /// stream's last packet comes, reordered. The merger never goes back:
    /// that packet is counted as the old stream and dropped, as a
    /// single-leg receiver drops it, and the new stream plays on.
    #[test]
    fn a_reordered_old_packet_after_a_restart_never_takes_the_stream_back() {
        let frames = 48;
        let old = stream(0x10, 1, 0, frames, 100);
        let new = stream(0x10, 7000, 900_000, frames, 40);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        let mut arrivals: Vec<(i64, usize, &Vec<u8>, bool)> = Vec::new();
        for (i, p) in old[..99].iter().enumerate() {
            arrivals.push((i as i64 * MS, 0, p, true));
            arrivals.push((i as i64 * MS + 2 * MS, 1, p, true));
        }
        for (i, p) in new.iter().enumerate() {
            arrivals.push(((100 + i) as i64 * MS, 0, p, false));
            arrivals.push(((100 + i) as i64 * MS + 2 * MS, 1, p, false));
        }
        // The slow leg's old #99, just after its new #0.
        arrivals.push((102 * MS + MS / 2, 1, &old[99], true));
        arrivals.sort_by_key(|a| (a.0, a.1));
        let mut new_out = 0;
        let mut restarted = false;
        for (at, leg, p, is_old) in arrivals {
            let o = m.offer(leg, p, at);
            if o == Offer::First && !is_old {
                restarted = true;
                new_out += 1;
            }
            assert!(
                !(restarted && is_old && o == Offer::First),
                "back to the old stream at {at}"
            );
        }
        assert_eq!(m.counts().restarts, 1);
        // The fast leg's #0 to #2 were held while the slow leg delivered
        // the old stream; the slow leg's copies bring them.
        assert_eq!(new_out, 40);
    }

    /// Steady state, two faults at once: one leg loses a burst longer than
    /// the delivering time, and the other leg, otherwise silent (it never
    /// brought the stream), brings one stray under the stream's SSRC with
    /// other numbers. Before the stage 4 rulings the stray was followed
    /// and cost the first leg's packets for the delivering time; now it
    /// needs a run, so it is held and nothing is lost.
    #[test]
    fn a_lone_stray_during_a_burst_loss_is_held() {
        let frames = 48;
        let s = stream(0x10, 1, 0, frames, 60);
        let stray = stream(0x10, 20_000, 400_000, frames, 1);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        for (i, p) in s[..20].iter().enumerate() {
            assert_eq!(m.offer(1, p, i as i64 * MS), Offer::First);
        }
        // Packets 20 to 34 lost on leg 1; the stray on leg 0 at 33 ms.
        assert_eq!(m.offer(0, &stray[0], 33 * MS), Offer::HeldBack);
        for (i, p) in s.iter().enumerate().skip(35) {
            assert_eq!(m.offer(1, p, i as i64 * MS), Offer::First, "packet {i}");
        }
        assert_eq!(m.counts().restarts, 0);
    }

    /// Stage 4, C1: leg 0 plays S; leg 1 is misconfigured and carries
    /// only X. One packet of X on leg 0 (one leg carrying both streams,
    /// or the wrong sender reaching it) is held: leg 1's held X is no
    /// agreement while a leg, leg 0 itself, delivers the stream.
    #[test]
    fn a_stray_of_the_misconfigured_legs_ssrc_on_the_leg_played_is_held() {
        let frames = 48;
        let s = stream(0x10, 1, 0, frames, 200);
        let x = stream(0x20, 900, 7000, frames, 200);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        for i in 0..200 {
            let at = i as i64 * MS;
            assert_eq!(m.offer(0, &s[i], at), Offer::First, "{i}");
            assert_eq!(m.offer(1, &x[i], at + MS / 4), Offer::HeldBack, "{i}");
            if i == 100 {
                // X's next packet, on leg 0.
                assert_eq!(m.offer(0, &x[101], at + MS / 2), Offer::HeldBack);
            }
        }
        assert_eq!(m.counts().restarts, 0);
        assert_eq!(m.leg_counts(0).first, 200);
    }

    /// Stage 4, C1: a held mark goes stale. Leg 1's last packet was held
    /// for X; leg 1 then stops (or its interface goes away). After leg 0,
    /// the leg played, pauses 20 ms, a stray of X on leg 0 is held, and X
    /// on leg 0 is followed only at the end of its run.
    #[test]
    fn a_stale_held_mark_is_no_agreement() {
        let frames = 48;
        for away in [false, true] {
            let s = stream(0x10, 1, 0, frames, 300);
            let x = stream(0x20, 900, 7000, frames, 300);
            let mut m = Merger::new(config(ReceiverClass::A, false, frames));
            let last = if away { 115 } else { 99 };
            for i in 0..100 {
                let at = i as i64 * MS;
                assert_eq!(m.offer(0, &s[i], at), Offer::First, "{i}");
                assert_eq!(m.offer(1, &x[i], at + MS / 2), Offer::HeldBack, "{i}");
            }
            for (i, p) in x.iter().enumerate().take(last + 1).skip(100) {
                assert_eq!(m.offer(1, p, i as i64 * MS + MS / 2), Offer::HeldBack);
            }
            if away {
                // Within the down time of its last packet, but gone.
                m.note_away(1);
            }
            // Leg 0 paused from 100 ms; X on leg 0 from 120 ms.
            let mut followed = None;
            for (i, p) in x.iter().enumerate().skip(120) {
                let o = m.offer(0, p, i as i64 * MS);
                if o == Offer::First && followed.is_none() {
                    followed = Some(i);
                }
            }
            // Leg 0 brought the stream: its run of X as one leg alone,
            // FOLLOW_AFTER packets (50 ms of 1 ms packets).
            assert_eq!(
                followed,
                Some(120 + FOLLOW_AFTER as usize - 1),
                "away {away}"
            );
        }
    }

    /// Stage 4, I1 and I2: at 125 us packets, leg 0, the leg played,
    /// pauses 10, 20 and 30 ms while leg 1, misconfigured (another SSRC,
    /// or the stream's SSRC with another timestamp base), keeps sending.
    /// The stream never moves: 50 packets are only 6.25 ms, and the run
    /// must also span 50 ms. Once leg 0 stops for good, leg 1 is followed
    /// at the end of a run of 50 ms of media (400 packets).
    #[test]
    fn at_125_us_a_pause_of_the_leg_played_moves_nothing() {
        let frames = 6;
        let p = packet_ns(frames);
        let n = 4000;
        let pauses = [(1000, 1080), (2000, 2160), (3000, 3240)];
        let stop = 3600;
        let s = stream(0x10, 1, 0, frames, n);
        for (what, other) in [
            ("ssrc", stream(0x20, 1, 0, frames, n)),
            ("timestamp", stream(0x10, 1, 77_777, frames, n)),
        ] {
            let mut m = Merger::new(config(ReceiverClass::A, false, frames));
            let mut followed = None;
            for i in 0..n {
                let at = i as i64 * p;
                let paused = pauses.iter().any(|&(a, b)| (a..b).contains(&i));
                if !paused && i < stop {
                    assert_eq!(m.offer(0, &s[i], at), Offer::First, "{what} {i}");
                }
                let o = m.offer(1, &other[i], at + p / 2);
                if o == Offer::First && followed.is_none() {
                    followed = Some(i);
                }
            }
            // Leg 0's last packet, 3599, comes just before leg 1's 3599:
            // the run is 3599 on, and its 400th packet (50 ms) follows.
            let run = (FOLLOW_FLOOR_NS / p) as usize;
            assert_eq!(followed, Some(stop - 1 + run - 1), "{what}");
            assert_eq!(m.counts().restarts, 1, "{what}");
        }
    }

    /// The documented limit (module docs), pinned: steady state, leg 0
    /// has brought the stream (its copies), then one leg loses a burst
    /// longer than the delivering time while leg 0, quiet since, brings
    /// one stray under the stream's SSRC with other numbers. Leg 0's path
    /// carries the stream, so the stray is taken as its sender restarting
    /// (as one leg alone): followed, and the merger keeps the stream from
    /// going back for the down time (10 ms here): leg 1's packets within
    /// it are held, and every packet after it is handed on again.
    #[test]
    fn a_lone_stray_on_a_leg_that_brought_the_stream_costs_at_most_the_down_time() {
        let frames = 48;
        let s = stream(0x10, 1, 0, frames, 60);
        let stray = stream(0x10, 20_000, 400_000, frames, 1);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        for (i, p) in s[..20].iter().enumerate() {
            assert_eq!(m.offer(1, p, i as i64 * MS), Offer::First);
            assert_eq!(m.offer(0, p, i as i64 * MS + MS / 4), Offer::Copy);
        }
        // Packets 20 to 34 lost on leg 1; leg 0 quiet; the stray on leg 0
        // at 33 ms.
        assert_eq!(m.offer(0, &stray[0], 33 * MS), Offer::First);
        for (i, p) in s.iter().enumerate().skip(35) {
            let o = m.offer(1, p, i as i64 * MS);
            let within = i as i64 * MS - 33 * MS <= DOWN_FLOOR_NS;
            let want = if within {
                Offer::HeldBack
            } else {
                Offer::First
            };
            assert_eq!(o, want, "packet {i}");
        }
    }

    /// Stage 4, the remaining limit pinned as accepted (review m2): a
    /// degrade to a leg on the stream's SSRC with another timestamp base
    /// (leg 1; leg 0 cut), then leg 0 back with the old stream. Both legs
    /// have brought the stream, so each 10 ms pause of the leg played
    /// moves the stream to the other at once, and each move restarts the
    /// moving leg's second of being held: while such pauses come less
    /// than a second apart, the stream alternates (a restart-sized break
    /// each time). Once the leg held has been held a second with nothing
    /// agreeing, it is said to disagree, and a pause no longer moves it.
    #[test]
    fn after_a_same_ssrc_degrade_short_pauses_alternate_until_a_leg_is_said_to_disagree() {
        let frames = 48;
        let n = 2600;
        let (cut, back) = (200, 400);
        let s = stream(0x10, 1, 0, frames, n);
        // Another base, far beyond the ring: not the stream ahead.
        let other = stream(0x10, 1, 10_000_000, frames, n);
        // Leg 1 pauses at 500 and 900, leg 0 at 700 and, after leg 1 has
        // been held over a second, at 2300.
        let paused = |leg: usize, i: usize| match leg {
            0 => (700..710).contains(&i) || (2300..2310).contains(&i),
            _ => (500..510).contains(&i) || (900..910).contains(&i),
        };
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        let mut played = vec![None; n];
        for i in 0..n {
            let at = i as i64 * MS;
            if (i < cut || i >= back) && !paused(0, i) && m.offer(0, &s[i], at) == Offer::First {
                played[i] = Some(0);
            }
            if !paused(1, i) && m.offer(1, &other[i], at + MS / 2) == Offer::First {
                played[i] = Some(1);
            }
        }
        // Leg 1 taken after its run once leg 0 was cut; then each pause
        // of the leg played moves the stream: to leg 0 (500), to leg 1
        // (700), to leg 0 (900). Leg 1 is then held from about 910 ms and
        // said to disagree a second later, so leg 0's pause at 2300 moves
        // nothing.
        // Which leg's packet was handed on, from each change on (none:
        // a pause of the leg played, or a run held).
        let runs: Vec<(usize, Option<usize>)> = (0..n)
            .filter(|&i| i == 0 || played[i] != played[i - 1])
            .map(|i| (i, played[i]))
            .collect();
        assert_eq!(
            runs,
            [
                (0, Some(0)),
                (200, None),
                (248, Some(1)),
                (500, None),
                (510, Some(0)),
                (700, None),
                (709, Some(1)),
                (900, None),
                (910, Some(0)),
                (2300, None),
                (2310, Some(0)),
            ]
        );
        assert!((2300..2310).all(|i| played[i].is_none()));
        assert_eq!(m.counts().restarts, 4);
        assert_eq!(m.leg_counts(1).disagreements, 1);
    }

    /// Stage 4, I4: a leg that brought the stream (copies, for half a
    /// second), then re-patched to a misconfigured sender (another SSRC,
    /// or the stream's SSRC with another timestamp base), at 1 ms and at
    /// 125 us packets. Once it is said to disagree (held a second with
    /// nothing agreeing), it no longer counts as the stream's path: a
    /// pause of 10, 20 or 30 ms of the leg played moves nothing.
    #[test]
    fn a_leg_repatched_after_bringing_the_stream_cannot_take_it_once_said_to_disagree() {
        for frames in [48, 6] {
            let p = packet_ns(frames);
            let per_ms = (MS / p) as usize;
            let n = 3000 * per_ms;
            let repatch = 500 * per_ms;
            // Pauses of the leg played, all after the leg is said to
            // disagree (a second after the re-patch).
            let pauses =
                [(1700, 1710), (2000, 2020), (2400, 2430)].map(|(a, b)| (a * per_ms, b * per_ms));
            let s = stream(0x10, 1, 0, frames, n);
            for (what, other) in [
                ("ssrc", stream(0x20, 1, 0, frames, n)),
                ("timestamp", stream(0x10, 1, 77_777, frames, n)),
            ] {
                let mut m = Merger::new(config(ReceiverClass::A, false, frames));
                let mut said = false;
                for i in 0..n {
                    let at = i as i64 * p;
                    let paused = pauses.iter().any(|&(a, b)| (a..b).contains(&i));
                    if !paused {
                        assert_eq!(m.offer(0, &s[i], at), Offer::First, "{what} {frames} {i}");
                    }
                    let b = if i < repatch { &s[i] } else { &other[i] };
                    let o = m.offer(1, b, at + p / 2);
                    if i >= repatch {
                        assert_eq!(o, Offer::HeldBack, "{what} {frames} {i}");
                    }
                    if i == pauses[0].0 {
                        said = m.leg_state(1, at) == LegState::Disagrees;
                    }
                }
                assert!(said, "{what} {frames}: said to disagree before the pauses");
                assert_eq!(m.counts().restarts, 0, "{what} {frames}");
                assert_eq!(m.leg_counts(1).disagreements, 1, "{what} {frames}");
            }
        }
    }

    /// Stage 4, I4 (b): after a 7b degrade at 125 us packets (leg 0 cut,
    /// leg 1's other SSRC followed), leg 0 comes back with the old stream.
    /// It is played again at the end of its 50 ms run, as the sender the
    /// stream was left for by mistake, and repeated 10 ms pauses of leg 1
    /// then do not move the stream back and forth.
    #[test]
    fn after_a_degrade_the_returning_leg_does_not_flap_on_short_pauses() {
        let frames = 6;
        let p = packet_ns(frames);
        let per_ms = (MS / p) as usize;
        let n = 1500 * per_ms;
        let (cut, back) = (200 * per_ms, 400 * per_ms);
        let pauses: Vec<(usize, usize)> = (0..8)
            .map(|k| (500 + 100 * k) * per_ms)
            .map(|a| (a, a + 10 * per_ms))
            .collect();
        let s = stream(0x10, 1, 0, frames, n);
        let x = stream(0x20, 1, 0, frames, n);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        let mut followed_x = None;
        // At the end of its 50 ms run, each.
        let run = (FOLLOW_FLOOR_NS / p) as usize;
        for i in 0..n {
            let at = i as i64 * p;
            if i < cut || i >= back {
                let o = m.offer(0, &s[i], at);
                if i >= back {
                    let played = i + 1 >= back + run;
                    assert_eq!(o == Offer::First, played, "leg 0 back: {i}");
                }
            }
            if !pauses.iter().any(|&(a, b)| (a..b).contains(&i)) {
                let o = m.offer(1, &x[i], at + p / 2);
                if o == Offer::First && followed_x.is_none() {
                    followed_x = Some(i);
                }
            }
        }
        // Leg 1 followed once, after the cut.
        assert_eq!(followed_x, Some(cut - 1 + run - 1));
        assert_eq!(m.counts().restarts, 2);
    }

    /// One leg alone: the sender restarts with the same SSRC, then goes
    /// back to the stream it had (as a sender switching between two
    /// sources would). The restart is followed at its first packet, as a
    /// single-leg receiver follows a restart under one SSRC. The return,
    /// 20 ms later (past the 10 ms within which the merger never goes
    /// back), is a restart again, followed at its first packet; a return
    /// within those 10 ms is the old stream, counted and dropped.
    #[test]
    fn a_restart_and_return_on_one_leg_lose_nothing() {
        let quick = {
            let old = stream(0x10, 1, 0, 48, 200);
            let new = stream(0x10, 5000, 900_000, 48, 5);
            let mut m = Merger::new(config(ReceiverClass::A, false, 48));
            let mut arrivals: Vec<&Vec<u8>> = Vec::new();
            arrivals.extend(&old[..100]);
            arrivals.extend(&new);
            arrivals.extend(&old[105..110]);
            let offers: Vec<_> = arrivals
                .iter()
                .enumerate()
                .map(|(k, p)| m.offer(1, p, k as i64 * MS))
                .collect();
            assert!(offers[..105].iter().all(|&o| o == Offer::First));
            assert!(offers[105..].iter().all(|&o| o == Offer::HeldBack));
            m.counts()
        };
        assert_eq!((quick.restarts, quick.old_stream), (1, 5));
        let frames = 48;
        let old = stream(0x10, 1, 0, frames, 200);
        let new = stream(0x10, 5000, 900_000, frames, 20);
        let mut m = Merger::new(config(ReceiverClass::A, false, frames));
        let mut arrivals: Vec<&Vec<u8>> = Vec::new();
        arrivals.extend(&old[..100]);
        arrivals.extend(&new);
        arrivals.extend(&old[120..]);
        for (k, packet) in arrivals.iter().enumerate() {
            let o = m.offer(1, packet, k as i64 * MS);
            assert_eq!(o, Offer::First, "arrival {k}");
        }
        assert_eq!(m.counts().restarts, 2);
    }

    // The exhaustive search. Random seeds found a new attack in every round,
    // so this leaves nothing to chance: in a small world, every sequence of
    // the second leg's moves up to a depth, on either leg index, is played
    // and judged by a checker that knows the truth and sees only what the
    // merger returns.
    //
    // Worlds without a liar are judged by one principle: the merger is
    // never worse than a single-leg `Receiver` given the same packets.
    // Each leg's packets are fed to a `Receiver` of their own; every true
    // packet either of them accepts must be handed on by the merger,
    // once. The second leg relays true copies (early, late, beyond the
    // bound or the ring, or not at all) and may carry one stray: a copy
    // with other bytes before or after the first leg's, a foreign SSRC,
    // the stream's SSRC far ahead, or the stream's SSRC with other
    // numbers. The first leg drops out briefly or for longer, and may
    // stall, its packets coming together later (a gap beyond the time a
    // leg counts as delivering); the sender may restart under its SSRC.
    //
    // Worlds with a liar: it also lies, forges predictable packets ahead,
    // and moves to another SSRC; the honest leg's packets that continue
    // the stream within the ring are never held (G2), and the stream
    // never moves to another SSRC or jumps beyond the ring in so few
    // packets. Either policy; under Stop, only a differing copy stops,
    // and nothing is handed on after.

    /// Packets of 10 ms (480 frames, 16-bit mono) at Class A: the bound is
    /// one packet, the ring four. The first leg's packet i comes at
    /// i·P + P/2; every payload is silence, so a forger can send any
    /// packet's true bytes before it is sent.
    const XP: i64 = 10 * MS;
    const XF: u32 = 480;
    const X_RING: i64 = 4 * XF as i64;
    /// Packets before the search, steps searched, and steps after.
    const X_WARM: i64 = 3;
    const X_DEPTH: i64 = 4;
    const X_TAIL: i64 = 3;
    /// Steps after the search where the sender restarts: the new stream
    /// runs on past the settling time, under the strict rule again; by
    /// default past a short fault's, and in the long search also past a
    /// stray's 20 packets ahead.
    const X_RESTART_TAIL: i64 = 12;
    const X_LONG_TAIL: i64 = 25;
    /// Where the sender restarts, in worlds where it does.
    const X_RESTART: i64 = 5;
    /// The time a leg counts as delivering, in this world (in the merger,
    /// at least 10 ms): a leg is down once it has missed a packet.
    const X_WINDOW: i64 = 3 * XP / 2;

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
        /// The stream's SSRC with numbers that do not continue it.
        Disc,
    }

    impl Act {
        /// A stray, where nobody lies: one per path.
        fn stray(self) -> bool {
            matches!(
                self,
                Act::LieBack(_) | Act::LieAhead(_) | Act::Other | Act::Disc
            )
        }
    }

    /// The moves at step i. Late by 1 packet is within the bound and a
    /// packet (lag 1.5 packets: the first leg's copy comes P/2 after the
    /// sender), by 5 beyond the ring. Strays where nobody lies: other
    /// bytes before or after the first leg's copy, a foreign SSRC, 20
    /// packets ahead, other numbers.
    const TRUE_ACTS: [Act; 9] = [
        Act::Nothing,
        Act::True(0),
        Act::True(1),
        Act::True(5),
        Act::LieBack(0),
        Act::LieBack(1),
        Act::LieAhead(20),
        Act::Other,
        Act::Disc,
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
        /// The sender restarts, under its SSRC, at packet [`X_RESTART`].
        restart: bool,
        /// Steps after the search.
        tail: i64,
    }

    /// Streams: the sender's, its restart, another SSRC, a stray under
    /// the sender's SSRC.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Sid {
        Old,
        New,
        Other,
        Stray,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Id {
        Stream(i64),
        Other(i64),
        Stray(i64),
    }

    impl Id {
        fn index(self) -> i64 {
            match self {
                Id::Stream(x) | Id::Other(x) | Id::Stray(x) => x,
            }
        }
    }

    impl World {
        fn sid(&self, id: Id) -> Sid {
            match id {
                Id::Stream(i) if self.restart && i >= X_RESTART => Sid::New,
                Id::Stream(_) => Sid::Old,
                Id::Other(_) => Sid::Other,
                Id::Stray(_) => Sid::Stray,
            }
        }

        fn packet(&self, id: Id, lie: bool) -> Vec<u8> {
            let (ssrc, sequence, timestamp) = match (id, self.sid(id)) {
                (Id::Stream(i), Sid::New) => {
                    let n = i - X_RESTART;
                    (0x5EED, 3000 + n as u16, 70_000 + n as u32 * XF)
                }
                (Id::Stream(i), _) => (0x5EED, 1000 + i as u16, 5000 + i as u32 * XF),
                (Id::Other(n), _) => (0x0BAD, 7000 + n as u16, 90_000 + n as u32 * XF),
                (Id::Stray(n), _) => (0x5EED, 20_000 + n as u16, 400_000 + n as u32 * XF),
            };
            let mut buf = vec![if lie { 0x55 } else { 0 }; HEADER_LEN + 2 * XF as usize];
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
            encoding: Encoding::L16,
            channels: 1,
            packet_frames: XF,
            ring_frames: X_RING as usize,
            on_disagreement: policy,
        });
        // A small world: a small table, and leg times in packets (a leg
        // is down once it has missed one).
        m.table = vec![Entry::EMPTY; 16].into_boxed_slice();
        m.silent_ns = 3 * XP;
        m.down_ns = X_WINDOW;
        m
    }

    /// A single-leg receiver as the session would make one for the world.
    fn x_receiver() -> Receiver {
        Receiver::new(ReceiverConfig {
            payload_type: PT,
            encoding: Encoding::L16,
            channels: 1,
            sample_rate: RATE,
            capacity_frames: X_RING as usize,
            used: crate::ring::ChannelSet::ALL,
        })
    }

    const X_IDS: usize = 32;
    const X_LOG: usize = 48;
    const X_FAULTS: usize = 8;

    /// The checker. It knows the truth and sees only the merger's answers.
    #[derive(Clone)]
    struct Judge {
        w: World,
        /// Each packet of the sender's handed on.
        out: [bool; X_IDS],
        /// Whether the copy handed on was a lie, if one was.
        out_lie: [Option<bool>; X_IDS],
        /// The highest packet of each stream handed on, and when it came.
        top: [Option<(i64, i64)>; 4],
        merged: Option<Sid>,
        /// Each leg's packets, in the order offered: what, a lie, when.
        log: [[(Id, bool, i64); X_LOG]; 2],
        logged: [usize; 2],
        /// For each packet, whether a copy was held across the restart
        /// (1), or met another fate (2).
        fate: [u8; X_IDS],
        others: i64,
        strays: u32,
        /// The first leg's packets not yet sent, from this one.
        stalled: Option<i64>,
        /// Faults besides the sender's restart (a stray, a stall): from
        /// when, and until when they may keep the stream away.
        faults: [(i64, i64); X_FAULTS],
        nfaults: usize,
        /// When the new stream was first handed on.
        new_at: Option<i64>,
        /// Without a restart: a stray followed while the other leg was
        /// silent past the window; that leg, when, and the newest packet
        /// handed on before it.
        quiet_stray: Option<(usize, i64, i64)>,
        /// A copy met the one handed on with other bytes.
        differed: bool,
        stopped: bool,
    }

    impl Judge {
        fn new(w: World) -> Self {
            Judge {
                w,
                out: [false; X_IDS],
                out_lie: [None; X_IDS],
                top: [None; 4],
                merged: None,
                log: [[(Id::Stream(0), false, 0); X_LOG]; 2],
                logged: [0; 2],
                fate: [0; X_IDS],
                others: 0,
                strays: 0,
                stalled: None,
                faults: [(0, 0); X_FAULTS],
                nfaults: 0,
                new_at: None,
                quiet_stray: None,
                differed: false,
                stopped: false,
            }
        }

        /// Whether packet `x` of stream `s` is further ahead of where that
        /// stream is due at `at` than the ring holds.
        fn jump(&self, s: Sid, x: i64, at: i64) -> bool {
            self.top[s as usize].is_some_and(|(top, came)| {
                let due = (at - came) * RATE as i64 / 1_000_000_000;
                (x - top) * XF as i64 > X_RING + due
            })
        }

        /// Whether packet `x` of stream `s` is behind the newest handed on
        /// by more than the ring holds.
        fn beyond_ring(&self, s: Sid, x: i64) -> bool {
            self.top[s as usize].is_some_and(|(top, _)| (top - x) * XF as i64 > X_RING)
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
            let s = self.w.sid(id);
            let x = id.index();
            let what = || {
                let who = if first { "first" } else { "second" };
                let lie = if lie { ", other bytes" } else { "" };
                format!("{id:?} ({s:?}{lie}) from leg {leg} ({who}) at {at}: {o:?}")
            };
            self.log[leg][self.logged[leg]] = (id, lie, at);
            self.logged[leg] += 1;
            let stream = matches!(id, Id::Stream(_));
            let done = stream && self.out[x as usize];
            // Stop: from the first Stopped nothing more is handed on, and
            // only a copy whose bytes differ from the one handed on stops.
            let differs = stream && self.out_lie[x as usize].is_some_and(|l| l != lie);
            if differs && matches!(o, Offer::Copy | Offer::Stopped) {
                self.differed = true;
            }
            if o == Offer::Stopped {
                if self.w.policy != Disagreement::Stop || !self.differed {
                    return Err(format!("stopped without cause: {}", what()));
                }
                self.stopped = true;
            } else if self.stopped {
                return Err(format!("handed on after a stop: {}", what()));
            }
            let elsewhere = self.merged.is_some_and(|ms| ms != s);
            let jump = !elsewhere && self.jump(s, x, at);
            if stream {
                // Each copy's fate: held while the stream handed on was the
                // other side of the sender's restart, or anything else.
                let across = matches!(
                    (s, self.merged),
                    (Sid::New, Some(Sid::Old)) | (Sid::Old, Some(Sid::New))
                );
                // Or an old packet within the window after the new
                // stream was followed: dropped, as ruled.
                let settling = s == Sid::Old && self.new_at.is_some_and(|t| at - t <= X_WINDOW);
                let early = o == Offer::HeldBack && (across && self.other_on(leg, at) || settling);
                self.fate[x as usize] |= if early { 1 } else { 2 };
            }
            if o == Offer::First {
                // Never back to the old stream within the window after
                // the new one was followed.
                if s == Sid::Old && self.new_at.is_some_and(|t| at - t <= X_WINDOW) {
                    return Err(format!("back to the old stream: {}", what()));
                }
                let quiet = self.logged[1 - leg] == 0
                    || at - self.log[1 - leg][self.logged[1 - leg] - 1].2 > X_WINDOW;
                if !self.w.restart && elsewhere && (lie || s == Sid::Stray) && quiet {
                    let newest = self.top[Sid::Old as usize].map_or(-1, |(t, _)| t);
                    self.quiet_stray.get_or_insert((1 - leg, at, newest));
                }
                // Never twice.
                if done {
                    return Err(format!("handed on twice: {}", what()));
                }
                // A liar, in so few packets, never moves the stream to
                // another SSRC nor jumps it beyond the ring.
                if self.w.liar && (s == Sid::Other || jump) {
                    return Err(format!("G4: {}", what()));
                }
                if s == Sid::New && self.merged != Some(Sid::New) {
                    self.new_at = Some(at);
                }
                self.merged = Some(s);
                if self.top[s as usize].is_none_or(|(t, _)| x > t) {
                    self.top[s as usize] = Some((x, at));
                }
                if stream {
                    self.out[x as usize] = true;
                    self.out_lie[x as usize] = Some(lie);
                }
            }
            if self.w.liar && first && matches!(o, Offer::HeldBack | Offer::Stale) {
                // G2: the honest leg's packets that continue the stream
                // within the ring are never held, whatever the liar's
                // copies said. Exempt: the stream carried past the ring
                // (the residual).
                let exempt = match o {
                    Offer::HeldBack => elsewhere || jump,
                    _ => elsewhere || self.beyond_ring(s, x),
                };
                if !exempt {
                    return Err(format!("G2: {}", what()));
                }
            }
            Ok(())
        }

        /// The path differential in this path: the largest difference
        /// between two arrivals of one true packet.
        fn differential(&self) -> i64 {
            let times = |x: i64| {
                self.log
                    .iter()
                    .zip(self.logged)
                    .flat_map(|(log, n)| log[..n].iter())
                    .filter(move |&&(id, lie, _)| id == Id::Stream(x) && !lie)
                    .map(|e| e.2)
            };
            (0..X_IDS as i64)
                .filter_map(|x| Some(times(x).max()? - times(x).min()?))
                .max()
                .unwrap_or(0)
        }

        /// The other leg than `leg`, truthfully: its latest packet was of
        /// the stream handed on and came within the window.
        fn other_on(&self, leg: usize, at: i64) -> bool {
            let o = 1 - leg;
            let n = self.logged[o];
            n > 0 && {
                let (id, _, t) = self.log[o][n - 1];
                Some(self.w.sid(id)) == self.merged && at - t <= X_WINDOW
            }
        }

        fn fault(&mut self, from: i64, to: i64) {
            self.faults[self.nfaults] = (from, to);
            self.nfaults += 1;
        }

        /// Until when, after the sender's restart, packets may be lost:
        /// the settling time (the path differential, or the window if
        /// longer); with a second fault (a stray, a stall, an outage)
        /// during it, that time again after the fault ends; and whether
        /// there was such a fault.
        fn settled(&self, settle: i64) -> (i64, bool) {
            let restart = X_RESTART * XP;
            let (from, to) = self.w.outage;
            let outage = (from < to).then_some((from * XP, to * XP + XP / 2));
            let mut end = restart + settle;
            let mut faulted = false;
            if !self.w.restart {
                return (end, false);
            }
            for (s, e) in self.faults[..self.nfaults].iter().copied().chain(outage) {
                if s <= restart + settle && e >= restart {
                    end = end.max(e + settle);
                    faulted = true;
                }
            }
            (end, faulted)
        }

        /// The principle, at the end of a path: every true packet of the
        /// sender's that a single-leg receiver on either leg accepted was
        /// handed on. Exempt, as ruled, only around a sender's restart: a
        /// packet of the new stream sent within the settling time (the
        /// path differential, or the window if longer) of the restart;
        /// with a second fault during it (a stray, a stall, an outage),
        /// one sent within that time after the fault ends, a stray ahead
        /// of the stream ending where the stream reaches it; a packet of
        /// the old stream held while the other leg delivered the new one
        /// or within the window after it was followed, or, with a second
        /// fault, offered between the restart and that end. Never twice
        /// and never back to the old stream within the window, without
        /// exemption. Without a restart, one exemption, the known limit:
        /// a stray followed on one leg while the other had been silent
        /// past the window costs that other leg's packets offered within
        /// the window after it, and its late packets (stalled, not past
        /// the newest packet handed on before the stray).
        fn principle(&self) -> Result<(), String> {
            // A receiver takes only what it was given: if every true packet
            // offered was handed on, there is nothing to ask it.
            let missing = (0..2).any(|leg| {
                self.log[leg][..self.logged[leg]].iter().any(
                    |&(id, lie, _)| matches!(id, Id::Stream(x) if !lie && !self.out[x as usize]),
                )
            });
            if !missing {
                return Ok(());
            }
            for leg in 0..2 {
                let mut r = x_receiver();
                for &(id, lie, at) in &self.log[leg][..self.logged[leg]] {
                    let taken = matches!(r.push(&self.w.packet(id, lie), at, None), Ok(Some(_)));
                    let Id::Stream(x) = id else { continue };
                    if !taken || lie || self.out[x as usize] {
                        continue;
                    }
                    // The known limit: a stray followed while this leg
                    // was silent past the window costs its packets for
                    // the window after it, and its late packets not past
                    // the stream's newest then; then the strict rule.
                    if self.quiet_stray.is_some_and(|(l, t, newest)| {
                        l == leg && at >= t && (at - t <= X_WINDOW || x <= newest)
                    }) {
                        continue;
                    }
                    // The restart bound: a packet of the new stream sent
                    // within the settling time of the restart; with a
                    // second fault during it, within the settling time
                    // after that fault ends.
                    let settle = self.differential().max(X_WINDOW);
                    let (end, faulted) = self.settled(settle);
                    let new = self.w.sid(id) == Sid::New && x * XP <= end;
                    // An old packet held while the other leg delivered the
                    // new stream, or (with a second fault) offered within
                    // that time after the restart.
                    let old = self.w.sid(id) == Sid::Old
                        && (self.fate[x as usize] == 1
                            || faulted && (X_RESTART * XP..=end).contains(&at));
                    if !(new || old) {
                        return Err(format!(
                            "worse than one leg: {id:?} from leg {leg} at {at}, \
                             which a receiver on that leg alone took, never handed on"
                        ));
                    }
                }
            }
            Ok(())
        }

        /// The first leg's packets due at step `i`: any stalled, then
        /// packet i, all at i·P + P/2, unless it stalls (or is out).
        fn first_leg(&mut self, m: &mut Merger, i: i64, stall: bool) -> Result<(), String> {
            let out = (self.w.outage.0..self.w.outage.1).contains(&i);
            if stall && !out {
                self.stalled.get_or_insert(i);
                return Ok(());
            }
            let at = i * XP + XP / 2;
            let from = self.stalled.take().unwrap_or(i);
            if from < i {
                self.fault(from * XP, at);
            }
            for k in from..=i {
                if !(self.w.outage.0..self.w.outage.1).contains(&k) {
                    self.offer(m, self.w.first, Id::Stream(k), false, at)?;
                }
            }
            Ok(())
        }

        /// One step: the second leg's move at i·P, then the first leg's.
        fn step(&mut self, m: &mut Merger, i: i64, act: Act, stall: bool) -> Result<(), String> {
            let second = 1 - self.w.first;
            let at = i * XP;
            if act.stray() {
                self.strays += 1;
            }
            if act.stray() {
                // A stray ahead of the stream carries it that far.
                let k = if let Act::LieAhead(k) = act { k } else { 0 };
                self.fault(at, at + k * XP);
            }
            match act {
                Act::Nothing => {}
                Act::True(k) => self.offer(m, second, Id::Stream(i - k), false, at)?,
                Act::LieBack(k) => self.offer(m, second, Id::Stream(i - k), true, at)?,
                Act::LieAhead(k) => self.offer(m, second, Id::Stream(i + k), true, at)?,
                Act::Forge(k) => self.offer(m, second, Id::Stream(i + k), false, at)?,
                Act::Other => {
                    let n = self.others;
                    self.others += 1;
                    self.offer(m, second, Id::Other(n), false, at)?;
                }
                Act::Disc => self.offer(m, second, Id::Stray(i), false, at)?,
            }
            self.first_leg(m, i, stall)
        }
    }

    fn x_valid(j: &Judge, i: i64, act: Act) -> bool {
        match act {
            // One stray per path where nobody lies.
            _ if !j.w.liar && act.stray() && j.strays > 0 => false,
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
                .filter(|&&(a, stall)| a != Act::Nothing || stall)
                .count();
            let entry = (
                len,
                format!("{w:?} after {path:?} (move, first leg stalls): {e}"),
            );
            let best = self.shortest.entry(kind).or_insert_with(|| entry.clone());
            if len < best.0 {
                *best = entry;
            }
        }
    }

    /// Plays every move sequence from step `i`; a violation ends that
    /// branch. Without a liar the first leg may also stall at each step.
    fn x_search(m: &Merger, j: &Judge, i: i64, path: &mut Vec<(Act, bool)>, found: &mut Found) {
        if i == X_WARM + X_DEPTH {
            let (mut m, mut j) = (m.clone(), j.clone());
            for t in i..i + j.w.tail {
                if let Err(e) = j.step(&mut m, t, Act::Nothing, false) {
                    return found.add(j.w, path, e);
                }
            }
            if !j.w.liar && j.w.policy == Disagreement::FirstWins {
                if let Err(e) = j.principle() {
                    return found.add(j.w, path, e);
                }
            }
            found.paths += 1;
            return;
        }
        let acts: &[Act] = if j.w.liar { &LIAR_ACTS } else { &TRUE_ACTS };
        let stalls: &[bool] = if j.w.liar { &[false] } else { &[false, true] };
        for &stall in stalls {
            for &act in acts {
                if !x_valid(j, i, act) {
                    continue;
                }
                let (mut m2, mut j2) = (m.clone(), j.clone());
                path.push((act, stall));
                match j2.step(&mut m2, i, act, stall) {
                    Ok(()) => x_search(&m2, &j2, i + 1, path, found),
                    Err(e) => found.add(j.w, path, e),
                }
                path.pop();
            }
        }
    }

    fn x_worlds(restart_tail: i64) -> Vec<World> {
        let mut worlds = Vec::new();
        for first in [0, 1] {
            for liar in [false, true] {
                for policy in [Disagreement::FirstWins, Disagreement::Stop] {
                    // No outage; one of a packet; one of three.
                    for outage in [(0, 0), (X_WARM, X_WARM + 2), (X_WARM, X_WARM + 4)] {
                        for relay in [false, true] {
                            for restart in [false, true] {
                                // A liar's world has no restart of its
                                // own; where nobody lies, Stop acts only on
                                // a differing copy.
                                let stop = policy == Disagreement::Stop;
                                if (liar && restart) || (!liar && stop && (restart || outage.1 > 0))
                                {
                                    continue;
                                }
                                worlds.push(World {
                                    first,
                                    liar,
                                    policy,
                                    outage,
                                    relay,
                                    restart,
                                    tail: if restart { restart_tail } else { X_TAIL },
                                });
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
            let mut warm = j.step(&mut m, i, Act::Nothing, false);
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

    /// The exhaustive search: every world, every sequence of moves to the
    /// depth (see above for what is judged).
    #[test]
    fn exhaustive_search_keeps_the_guarantees() {
        x_search_all(X_RESTART_TAIL);
    }

    /// As above, with the new stream running on past a stray's lead.
    #[test]
    #[ignore = "long: run with --include-ignored"]
    fn exhaustive_search_keeps_the_guarantees_long() {
        x_search_all(X_LONG_TAIL);
    }

    fn x_search_all(restart_tail: i64) {
        let mut found = Found::default();
        for w in x_worlds(restart_tail) {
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
        eprintln!("exhaustive: {} paths", found.paths);
        assert!(found.paths > 1_000_000, "{}", found.paths);
    }
}

/// What is booked, exactly, and the edges of the rules: written against
/// the changes to this file that no test noticed.
#[cfg(test)]
mod books {
    use super::*;
    use crate::ring::Snapshot;
    use crate::sender::Packetizer;

    const MS: i64 = 1_000_000;
    const RING: usize = 32_768;

    fn config(legs: usize, frames: u32) -> MergeConfig {
        MergeConfig {
            legs,
            class: ReceiverClass::A,
            hbr: false,
            sample_rate: 48_000,
            payload_type: 97,
            encoding: Encoding::L24,
            channels: 1,
            packet_frames: frames,
            ring_frames: RING,
            on_disagreement: Disagreement::FirstWins,
        }
    }

    /// Packet `i` of stream `ssrc`, `frames` frames each.
    fn sized(ssrc: u32, i: i64, frames: i64) -> Vec<u8> {
        let mut out = Vec::new();
        Packetizer::new(97, Encoding::L24, 1, ssrc, i as u16).packet(
            (i * frames) as u32,
            &vec![0.25; frames as usize],
            &mut out,
        );
        out
    }

    fn packet(i: i64) -> Vec<u8> {
        sized(7, i, 48)
    }

    fn head(sequence: u16, timestamp: u32) -> Head {
        Head {
            ssrc: 7,
            sequence,
            timestamp,
            frames: 48,
        }
    }

    #[test]
    fn counts_come_out_of_the_words_as_they_went_in() {
        let words: [u64; LEG_COUNT_WORDS] = std::array::from_fn(|n| 1_000 + n as u64);
        let counts = LegCounts::from_words(words);
        assert_eq!(counts.words(), words);
        assert_eq!((counts.packets, counts.foreign), (1_000, 1_025));
        let shared =
            std::sync::Arc::from([Snapshot::new([0; LEG_COUNT_WORDS]), Snapshot::new(words)]);
        let reader = LegCountsReader::new(shared, 1);
        assert_eq!(reader.read().words(), words);
        assert_eq!(reader.try_read().map(|c| c.words()), Some(words));
        assert!(format!("{reader:?}").contains("leg: 1"));
        let said = [
            LegDisagreement::Ssrc,
            LegDisagreement::Timestamps,
            LegDisagreement::Jump,
        ]
        .map(|d| d.to_string());
        assert!(said.iter().all(|s| s.len() > 5), "{said:?}");
    }

    #[test]
    fn the_sizes_are_what_the_configuration_asks_for() {
        assert_eq!(ReceiverClass::C.pd_bound_ns(true), 150 * MS);
        assert_eq!(ReceiverClass::C.pd_bound_ns(false), 450 * MS);
        // The ring's packets, or twice the bound's and one, to a power of 2.
        assert_eq!(slots(480, 32_768, 6), 8_192);
        assert_eq!(slots(480 * 45, 4_800, 6), 8_192);
        assert_eq!(slots(6_144, 48, 6), 4_096, "2 x 1,024 + 1");
        assert_eq!(slots(480, 32_768, 48), MIN_SLOTS);
        assert_eq!(slots(1 << 20, 48, 1), MAX_SLOTS);
        let m = Merger::new(config(3, 6));
        assert_eq!((m.sample_rate(), m.window_packets()), (48_000, 8_192));
        assert_eq!(
            m.memory_bytes(),
            std::mem::size_of::<Merger>()
                + 8_192 * std::mem::size_of::<Entry>()
                + 3 * std::mem::size_of::<Leg>()
                + 4 * SEEN * 4
        );
        // 20 packet times where that is more than 50 ms.
        assert_eq!(m.silent_ns(), 50 * MS);
        assert_eq!(Merger::new(config(2, 192)).silent_ns(), 80 * MS);
    }

    #[test]
    fn where_a_packet_stands_in_its_stream() {
        let first = head(65_530, 4_294_967_000);
        // Every packet of a stream has one base, across both wraps.
        for n in 0..70_000u32 {
            let h = head(
                first.sequence.wrapping_add(n as u16),
                first.timestamp.wrapping_add(n * 48),
            );
            if u32::from(first.sequence) + n < 65_536 {
                assert_eq!(base(h), base(first));
            }
            assert_eq!(steps(first, h, 48), Some(i64::from(n)), "{n}");
        }
        assert_ne!(base(head(5, 1_000)), base(head(5, 1_001)));
        assert_ne!(base(head(5, 1_000)), base(head(6, 1_000)));
        // Not whole packets on, or a packet of no size.
        assert_eq!(steps(head(5, 1_000), head(5, 1_047), 48), None);
        assert_eq!(steps(head(5, 1_000), head(5, 1_000), 0), None);
        // One as far back as is remembered is not, and leaves the newest be.
        let mut track = Track::new(None);
        for n in 0..=SEEN as u32 {
            let h = head(n as u16, n * 48);
            track.take(track.relate(h), h);
        }
        for h in [head(0, 0), head(SEEN as u16, SEEN as u32 * 48)] {
            track.take(track.relate(h), h);
        }
        assert_eq!((track.reordered, track.duplicates), (1, 1));
    }

    #[test]
    fn the_digest_loses_neither_length_nor_bits() {
        let zeros = [0u8; 200];
        let all: std::collections::HashSet<u64> = (0..200).map(|n| digest(&zeros[..n])).collect();
        assert_eq!(all.len(), 200);
        let mut ones = [0u32; 64];
        for n in 0..4_000u64 {
            let d = digest(&n.to_le_bytes());
            for (bit, count) in ones.iter_mut().enumerate() {
                *count += (d >> bit) as u32 & 1;
            }
        }
        assert!(ones.iter().all(|n| (1_700..2_300).contains(n)), "{ones:?}");
        // A late byte reaches the lower half too.
        let (a, mut b) = ([1u8; 15], [1u8; 15]);
        b[14] ^= 0x80;
        assert_ne!(digest(&a) as u32, digest(&b) as u32);
    }

    /// Two paths 15 ms apart (class A: 10), each losing a few packets, one
    /// of them an unusable packet too: every count, and none twice.
    #[test]
    fn every_packet_of_two_late_and_lossy_legs_is_booked_once() {
        let mut m = Merger::new(config(2, 48));
        let (n, apart) = (600, 15);
        let lost = [[100, 101, 102, 300], [200, 300, 401, 402]];
        for t in 0..n + apart {
            for (leg, i) in [(0, t), (1, t - apart)] {
                if (0..n).contains(&i) && !lost[leg].contains(&i) {
                    let want = match leg == 0 || lost[0].contains(&i) {
                        true => Offer::First,
                        false => Offer::Copy,
                    };
                    let now = t * MS + leg as i64;
                    assert_eq!(m.offer(leg, &packet(i), now), want, "{leg} {i}");
                }
            }
        }
        // Another payload type, and half a frame.
        let mut other = packet(n);
        other[1] = 98;
        let half = &packet(n)[..13];
        for (leg, bytes) in [(0, &other[..]), (1, half), (1, &other[..])] {
            assert_eq!(m.offer(leg, bytes, (n + apart) * MS), Offer::Pass);
        }
        m.settle();
        m.settle();
        let all = m.counts();
        let want = MergeCounts {
            first: 599,
            copies: 593,
            lost: 1,
            reordered: 3,
            passed: 3,
            ..MergeCounts::default()
        };
        assert_eq!(all, want);
        let [a, b] = [0, 1].map(|leg| m.leg_counts(leg));
        assert_eq!((a.packets, a.first, a.copies, a.lost), (596, 596, 0, 4));
        assert_eq!((b.packets, b.first, b.copies, b.lost), (596, 3, 593, 4));
        // 200, 401 and 402 on A alone, 100 to 102 on B alone.
        assert_eq!((a.only_here, b.only_here), (3, 3));
        assert_eq!((a.unusable, b.unusable), (1, 2));
        // 0 to 588 but for the four lost: from 589 on A has stopped, and
        // B is 10 ms behind its newest or less.
        assert_eq!((a.beyond_bound, b.beyond_bound), (0, 589 - 4));
    }

    #[test]
    fn jitter_is_rfc_3550s_and_a_leg_left_alone_keeps_its_lag() {
        let mut m = Merger::new(config(2, 48));
        let late = |i: i64| (i * i * 37) % 700_000;
        let mut jitter = 0.0;
        for i in 0..500 {
            m.offer(0, &packet(i), i * MS + late(i));
            m.offer(1, &packet(i), (i + 3) * MS + late(i));
            if i > 0 {
                jitter += ((late(i) - late(i - 1)).abs() as f64 - jitter) / 16.0;
            }
        }
        let booked = m.leg_counts(0).jitter_ns;
        assert!((booked - jitter).abs() < 0.01, "{booked} not {jitter}");
        let lag = m.leg_counts(1).lag_ns;
        assert!(lag > 0.5e6, "{lag}");
        // From 10 ms after the other's last on, it is the stream.
        for i in 500..515 {
            m.offer(1, &packet(i), (i + 3) * MS);
        }
        let alone = m.leg_counts(1).lag_ns;
        for i in 515..900 {
            m.offer(1, &packet(i), (i + 3) * MS);
        }
        assert_eq!(m.leg_counts(1).lag_ns, alone);
    }

    #[test]
    fn a_leg_is_silent_after_its_time_and_not_at_it() {
        let mut m = Merger::new(config(3, 48));
        assert_eq!(m.leg_state(0, 0), LegState::Absent);
        m.offer(0, &packet(0), 0);
        assert_eq!(m.leg_state(0, 50 * MS), LegState::Active);
        assert_eq!(m.leg_state(0, 50 * MS + 1), LegState::Silent);
        // A gap that ends just then is still a loss; one later is not.
        m.offer(0, &packet(50), 50 * MS);
        assert_eq!((m.leg_counts(0).lost, m.leg_counts(0).silent), (49, 0));
        m.offer(0, &packet(101), 100 * MS + 1);
        assert_eq!((m.leg_counts(0).lost, m.leg_counts(0).silent), (49, 50));
        m.note_away(0);
        assert!(m.noted_away(0) && !m.noted_away(1));
        m.offer(0, &packet(111), 110 * MS);
        assert!(!m.noted_away(0));
        assert_eq!((m.leg_counts(0).lost, m.leg_counts(0).away), (49, 9));
    }

    #[test]
    fn the_leg_played_is_the_last_that_brought_the_stream_and_is_not_held() {
        let mut m = Merger::new(config(3, 48));
        assert_eq!([0, 1, 2].map(|leg| m.playing_leg(leg)), [1, 0, 0]);
        m.offer(2, &packet(0), 0);
        m.offer(1, &packet(0), MS);
        assert_eq!([0, 1, 2].map(|leg| m.playing_leg(leg)), [1, 2, 1]);
        m.offer(2, &packet(1), 2 * MS);
        assert_eq!([0, 1, 2].map(|leg| m.playing_leg(leg)), [2, 2, 1]);
        // Leg 0 brings another stream: held, and after the one that is not.
        assert_eq!(m.offer(0, &sized(9, 0, 48), 3 * MS), Offer::HeldBack);
        assert_eq!([0, 1, 2].map(|leg| m.held_back(leg)), [true, false, false]);
        assert_eq!((m.playing_leg(2), m.playing_leg(1)), (1, 2));
        assert_eq!((m.counts().held_back, m.leg_counts(0).ssrc_differs), (1, 1));
    }

    /// The numbers go on from the ring's end: at it, the packet is taken;
    /// one frame further it is a jump. And behind: as far back as the ring
    /// it is taken, and further it is stale.
    #[test]
    fn the_ring_is_the_edge_of_both_a_jump_and_a_repair() {
        // 64 frames a packet: 512 packets are the ring exactly.
        let at = |i: i64| sized(7, i, 64);
        let ring = RING as i64 / 64;
        for (ahead, want) in [(ring, Offer::First), (ring + 1, Offer::HeldBack)] {
            let mut m = Merger::new(config(2, 64));
            m.offer(0, &at(1_000), 0);
            m.offer(1, &at(1_000), 0);
            assert_eq!(m.offer(1, &at(1_000 + ahead), 0), want, "{ahead} on");
        }
        for (back, want) in [(ring, Offer::First), (ring + 1, Offer::Stale)] {
            let mut m = Merger::new(config(2, 64));
            m.offer(0, &at(1_000), 0);
            for i in 1_001..=1_000 + back {
                m.offer(0, &at(i + 1), (i - 1_000) * MS);
            }
            let now = (back + 1) * MS;
            assert_eq!(m.offer(1, &at(1_001), now), want, "{back} back");
            let (stale, beyond) = (m.leg_counts(1).outside_window, m.leg_counts(1).beyond_bound);
            assert_eq!(
                (stale, beyond),
                if want == Offer::Stale { (1, 0) } else { (0, 1) }
            );
        }
    }

    /// Both legs lose 423 ms: the next packet's slot is held by one that the
    /// ring could still hold as the stream stood, and no longer once this
    /// one is handed on.
    #[test]
    fn the_packet_after_a_long_loss_on_both_legs_finds_its_place() {
        let mut m = Merger::new(config(2, 48));
        for i in 0..=600 {
            m.offer(0, &packet(i), i * MS);
        }
        assert_eq!(m.window_packets(), 1_024);
        assert_eq!(m.offer(1, &packet(1_024), 1_024 * MS), Offer::First);
        assert_eq!(m.offer(0, &packet(1_024), 1_024 * MS), Offer::Copy);
    }

    /// Numbers that do not hold together: a packet of 48 frames after 1,101
    /// of one frame. Its slot holds one still in the ring, which could come
    /// again: that one stays.
    #[test]
    fn a_packet_whose_place_is_taken_is_not_handed_on() {
        let mut m = Merger::new(config(2, 48));
        for i in 0..1_101 {
            assert_eq!(m.offer(0, &sized(7, i, 1), i * MS / 48), Offer::First);
        }
        let mut long = packet(0);
        long[2..4].copy_from_slice(&1_101u16.to_be_bytes());
        long[4..8].copy_from_slice(&1_101u32.to_be_bytes());
        assert_eq!(m.offer(0, &long, 23 * MS), Offer::Stale);
        assert_eq!(m.offer(1, &sized(7, 77, 1), 23 * MS), Offer::Copy);
    }

    /// 96 frames of one channel described, 48 of two sent: known for what it
    /// is after three packets, and one stream from then on.
    #[test]
    fn a_stream_in_another_format_is_followed_by_its_true_frames() {
        let mut m = Merger::new(config(2, 96));
        let mut first = 0;
        for i in 0..200i64 {
            let mut p = sized(7, i, 96);
            p[4..8].copy_from_slice(&(i as u32 * 48).to_be_bytes());
            first += usize::from(m.offer(0, &p, i * MS) == Offer::First);
            m.offer(1, &p, i * MS + 1);
        }
        assert!(first >= 195, "{first} of 200 handed on");
        assert!(m.counts().restarts <= 3, "{:?}", m.counts());
    }

    /// A path that brings the stream in another format than described, `ahead` of the
    /// right one (or behind it), from the start or from packet 300 on: what is played is the
    /// right one's, and the other is said to disagree.
    #[test]
    fn a_path_in_another_format_gives_way_to_the_right_one() {
        use crate::receiver::{Receiver, ReceiverConfig};
        let wrong = |i: i64| {
            let mut out = Vec::new();
            Packetizer::new(97, Encoding::L16, 1, 7, i as u16).packet(
                (i * 48) as u32,
                &[0.25; 48],
                &mut out,
            );
            out
        };
        for (wrong_leg, ahead, from) in [
            (0, 1, 0),
            (0, 9, 0),
            (1, 1, 0),
            (0, -3, 0),
            (1, -1, 0),
            (0, 1, 300),
            (1, -1, 300),
        ] {
            let what = format!("leg {wrong_leg}, {ahead} packets ahead, from {from}");
            let mut m = Merger::new(config(2, 48));
            let mut r = Receiver::new(ReceiverConfig::new(97, Encoding::L24, 1, 48_000, RING));
            for i in 0..2_500i64 {
                let at = i * MS;
                let first = i + ahead;
                if first >= 0 {
                    let p = if first >= from {
                        wrong(first)
                    } else {
                        packet(first)
                    };
                    if m.offer(wrong_leg, &p, at) == Offer::First {
                        r.push(&p, at, None).unwrap();
                    }
                }
                let p = packet(i);
                if m.offer(1 - wrong_leg, &p, at + 1) == Offer::First {
                    r.push(&p, at + 1, None).unwrap();
                }
            }
            let mut out = vec![0.0; 48 * 500];
            r.reader().read(48 * 1_900, &mut out);
            let heard = out.iter().filter(|x| **x > 0.24).count();
            assert_eq!(heard, 48 * 500, "{what}: {:?}", r.counts());
            let now = 2_500 * MS;
            assert_eq!(m.leg_state(wrong_leg, now), LegState::Disagrees, "{what}");
            assert_eq!(m.leg_state(1 - wrong_leg, now), LegState::Active, "{what}");
            assert!(r.counts().misframed < 60, "{what}: {:?}", r.counts());
        }
    }

    /// A stranger on the other path, as described, is never heard for the true sender's being
    /// in another format, from the start or for a while; the true one is, as soon as its format
    /// is right. The same rule leaves a pair silent whose right path has another SSRC.
    #[test]
    fn a_path_in_another_format_does_not_give_way_to_a_stranger() {
        use crate::receiver::{Receiver, ReceiverConfig};
        let made = |encoding, ssrc, n: i64, level: f32| {
            let mut out = Vec::new();
            Packetizer::new(97, encoding, 1, ssrc, n as u16).packet(
                (n * 48) as u32,
                &[level; 48],
                &mut out,
            );
            out
        };
        for true_leg in [0, 1] {
            for (from, first) in [(1_000, 0), (0, 5), (1_000, 1_500)] {
                let what = format!("true leg {true_leg}, wrong from {from}, stranger from {first}");
                let mut m = Merger::new(config(2, 48));
                let mut r = Receiver::new(ReceiverConfig::new(97, Encoding::L24, 1, 48_000, RING));
                let mut heard = vec![0.0; 48];
                for i in 0..4_000i64 {
                    let encoding = match (from..3_000).contains(&i) {
                        true => Encoding::L16,
                        false => Encoding::L24,
                    };
                    let right = made(encoding, 7, i, 0.25);
                    let other = (i >= first).then(|| made(Encoding::L24, 9, i, 0.5));
                    for (leg, p) in [(true_leg, Some(right)), (1 - true_leg, other)] {
                        let at = i * MS + leg as i64;
                        if let Some(p) = p.filter(|p| m.offer(leg, p, at) == Offer::First) {
                            r.push(&p, at, None).unwrap();
                        }
                    }
                    if i >= 10 {
                        r.reader().read((i - 6) as u32 * 48, &mut heard);
                        assert!(heard.iter().all(|x| *x < 0.4), "{what}: at {i} ms");
                    }
                }
                assert!(heard.iter().all(|x| *x > 0.2), "{what}: the true one again");
                let state = m.leg_state(1 - true_leg, 4_000 * MS);
                assert_eq!(state, LegState::Disagrees, "{what}");
            }
        }
    }

    /// The sender changes its format, and the paths bring that some packets apart: the
    /// packets let through before it is found are silenced, but for one or two.
    #[test]
    fn a_change_of_format_leaves_little_noise_whatever_the_paths_are_apart() {
        use crate::receiver::{Receiver, ReceiverConfig};
        for apart in 0..12i64 {
            for from in [2, 100] {
                let mut m = Merger::new(config(2, 48));
                let mut r = Receiver::new(ReceiverConfig::new(97, Encoding::L24, 1, 48_000, RING));
                for i in 0..600i64 {
                    for (leg, n) in [(0, i), (1, i - apart)] {
                        if n < 0 {
                            continue;
                        }
                        let mut p = Vec::new();
                        let encoding = if n < from {
                            Encoding::L24
                        } else {
                            Encoding::L16
                        };
                        Packetizer::new(97, encoding, 1, 7, n as u16).packet(
                            (n * 48) as u32,
                            &[0.25; 48],
                            &mut p,
                        );
                        let at = i * MS + leg as i64;
                        if m.offer(leg, &p, at) == Offer::First {
                            r.push(&p, at, None).unwrap();
                        }
                    }
                }
                let mut out = vec![0.0; 48 * 400];
                r.reader().read(48 * from as u32, &mut out);
                let noise = out.iter().filter(|x| **x != 0.0).count();
                // Those whose step to the next was lost on the way: no more than without
                // holding a path back (which is what these figures are).
                let most = if (1..=2).contains(&apart) { 128 } else { 32 };
                assert!(noise <= most, "{apart} apart, from {from}: {noise}");
                assert!(r.counts().misframed > 400, "{:?}", r.counts());
            }
        }
    }

    /// What a pair hands on, by SSRC, in each 100 ms: `legs(ms)` is the SSRC and place of what each
    /// leg brings then. `choose` a leg at a time.
    fn by_ssrc(
        ms: i64,
        packet_frames: i64,
        choose: Option<(i64, usize)>,
        legs: impl Fn(i64) -> [Option<(u32, i64)>; 2],
    ) -> (Vec<Vec<u32>>, Merger) {
        let mut m = Merger::new(config(2, packet_frames as u32));
        let mut out = vec![Vec::new(); (ms / 100) as usize];
        let per_ms = 48 / packet_frames;
        for i in 0..ms * per_ms {
            let now = i / per_ms;
            if let Some((_, leg)) = choose.filter(|(at, _)| i == at * per_ms) {
                m.choose(leg);
            }
            for (leg, brings) in legs(now).into_iter().enumerate() {
                let Some((ssrc, place)) = brings else {
                    continue;
                };
                let p = sized(ssrc, place * per_ms + i % per_ms, packet_frames);
                let at = i * MS / per_ms + leg as i64;
                let heard = &mut out[(now / 100) as usize];
                if m.offer(leg, &p, at) == Offer::First && !heard.contains(&ssrc) {
                    heard.push(ssrc);
                }
            }
        }
        (out, m)
    }

    /// The true sender (7) on one path, a stranger (9) on the other for longer than a second: 2 s
    /// of silence do not let it in, and it is said. The true one is back at once; and so is one
    /// that restarted meanwhile, under a new SSRC, as soon as ever.
    #[test]
    fn a_stranger_heard_beside_the_stream_is_not_let_in_by_a_silence() {
        for packet_frames in [48, 6] {
            for leg in [0, 1] {
                let on = |leg: usize, a, b| if leg == 0 { [a, b] } else { [b, a] };
                for back in [7, 8] {
                    let (heard, m) = by_ssrc(6_000, packet_frames, None, |ms| {
                        let true_one = match ms {
                            0..2_000 => Some((7, ms)),
                            2_000..4_000 => None,
                            _ => Some((back, if back == 7 { ms } else { ms + 777 })),
                        };
                        on(leg, true_one, (ms >= 500).then_some((9, ms + 5_000)))
                    });
                    let what = format!("{packet_frames} frames, leg {leg}, back as {back}");
                    assert!(heard[..20].iter().all(|h| *h == [7]), "{what}: {heard:?}");
                    assert!(heard[20..40].iter().all(Vec::is_empty), "{what}: {heard:?}");
                    let slack = usize::from(back == 8);
                    assert!(
                        heard[40 + slack..].iter().all(|h| *h == [back]),
                        "{what}: {heard:?}"
                    );
                    assert!(!m.not_followed(1 - leg, 6_000 * MS));
                }
                let (_, m) = by_ssrc(3_000, packet_frames, None, |ms| {
                    let stranger = (ms >= 500).then_some((9, ms + 5_000));
                    on(leg, (ms < 2_000).then_some((7, ms)), stranger)
                });
                assert!(m.not_followed(1 - leg, 3_000 * MS));
                assert!(!m.not_followed(leg, 3_000 * MS));
            }
        }
    }

    /// A stranger that came less than a second before may be the sender restarting, and is
    /// followed; the true sender takes its place again within 100 ms, for good.
    #[test]
    fn a_true_sender_that_comes_back_takes_its_place_from_a_stranger() {
        for true_leg in [0, 1] {
            let (heard, _) = by_ssrc(8_000, 48, None, |ms| {
                let gone = (2_000..4_000).contains(&ms) || (5_000..6_000).contains(&ms);
                let legs = [
                    (!gone).then_some((7, ms)),
                    (ms >= 1_700).then_some((9, ms + 5_000)),
                ];
                if true_leg == 0 {
                    legs
                } else {
                    [legs[1], legs[0]]
                }
            });
            assert!(heard[21..40].iter().all(|h| *h == [9]), "{heard:?}");
            assert_eq!(heard[40], [9, 7]);
            assert!(heard[41..50].iter().all(|h| *h == [7]), "{heard:?}");
            assert!(heard[50..60].iter().all(Vec::is_empty), "{heard:?}");
            assert!(heard[60..].iter().all(|h| *h == [7]), "{heard:?}");
        }
    }

    /// Restarts under a new SSRC: on both paths, on one with the other cut, and with a path so late
    /// that it still brings the old stream for 1.5 s. Followed within 100 ms, and never back.
    #[test]
    fn a_true_restart_is_followed_as_fast_as_ever_and_for_good() {
        let sent = |ms: i64| if ms < 3_000 { (7, ms) } else { (8, ms + 777) };
        type Second = fn(i64) -> Option<i64>;
        let seconds: [(&str, Second); 5] = [
            ("both paths", Some),
            ("one 10 ms later", |ms| (ms >= 10).then(|| ms - 10)),
            ("one cut before", |ms| (ms < 2_500).then_some(ms)),
            ("one cut for a while", |ms| {
                (!(2_500..5_000).contains(&ms)).then_some(ms)
            }),
            ("one 1.5 s later", |ms| (ms >= 1_500).then(|| ms - 1_500)),
        ];
        for (what, second) in seconds {
            for first in [0, 1] {
                let (heard, _) = by_ssrc(7_000, 48, None, |ms| {
                    let legs = [Some(sent(ms)), second(ms).map(sent)];
                    if first == 0 {
                        legs
                    } else {
                        [legs[1], legs[0]]
                    }
                });
                assert!(heard[..30].iter().all(|h| *h == [7]), "{what}: {heard:?}");
                assert!(heard[31..].iter().all(|h| *h == [8]), "{what}: {heard:?}");
            }
        }
    }

    /// Who knows better than the merger says which leg it is: at once, and it stays.
    #[test]
    fn the_leg_chosen_is_taken_and_kept() {
        let legs = |ms: i64| [(ms < 2_000).then_some((7, ms)), Some((9, ms + 5_000))];
        let (heard, _) = by_ssrc(4_000, 48, Some((3_000, 1)), legs);
        assert!(heard[20..30].iter().all(Vec::is_empty), "{heard:?}");
        assert!(heard[30..].iter().all(|h| *h == [9]), "{heard:?}");
        // The stranger heard first is played; the other is chosen while both are there, and a
        // silence of its does not bring the first back.
        let (heard, _) = by_ssrc(6_000, 48, Some((2_000, 1)), |ms| {
            let true_one = ms >= 100 && !(4_000..5_000).contains(&ms);
            [Some((9, ms + 5_000)), true_one.then_some((7, ms))]
        });
        assert!(heard[..20].iter().all(|h| *h == [9]), "{heard:?}");
        assert!(heard[21..40].iter().all(|h| *h == [7]), "{heard:?}");
        assert!(heard[40..50].iter().all(Vec::is_empty), "{heard:?}");
        assert!(heard[50..].iter().all(|h| *h == [7]), "{heard:?}");
    }

    /// The stream was found to be in another format; a new one comes, under
    /// another SSRC and as described, of whose first packet each leg brings
    /// another. Read as they are, both are of one stream, and followed at
    /// once; as the format found before has it, they would not be.
    #[test]
    fn what_was_found_of_one_ssrc_is_not_held_against_the_next() {
        let mut m = Merger::new(config(2, 96));
        for i in 0..100i64 {
            let mut p = sized(7, i, 96);
            p[4..8].copy_from_slice(&(i as u32 * 48).to_be_bytes());
            m.offer(0, &p, i * MS);
            m.offer(1, &p, i * MS + 1);
        }
        let now = 130 * MS;
        assert_eq!(m.offer(0, &sized(9, 5_000, 96), now), Offer::HeldBack);
        assert_eq!(m.offer(1, &sized(9, 5_001, 96), now + 1), Offer::First);
    }

    /// Packets shorter than described: the table holds fewer of them than
    /// the ring does, and one further back than the table is stale also
    /// where its slot is empty.
    #[test]
    fn a_repair_from_further_back_than_the_table_is_stale() {
        let mut m = Merger::new(config(2, 48));
        let slots = m.window_packets() as i64;
        assert_eq!(slots, 1_024);
        for i in 0..5 * slots {
            if i % slots != 77 {
                m.offer(0, &sized(7, i, 6), i * MS / 8);
            }
        }
        let now = 5 * slots * MS / 8;
        let newest = 5 * slots - 1;
        for (i, want) in [
            (3 * slots + 77, Offer::Stale),
            (4 * slots + 77, Offer::First),
        ] {
            assert!((newest - i) * 6 < RING as i64);
            assert_eq!(m.offer(1, &sized(7, i, 6), now), want, "{i}");
        }
    }

    /// What a leg brings again: numbers it had, some of them brought first
    /// by the other leg, are a step back also where only the table knows
    /// that; each twice is one run; the same few over and over are none.
    #[test]
    fn a_step_back_is_known_from_the_table_and_a_loop_is_none() {
        let at = |i: i64| sized(7, i, 6);
        let start = || {
            let mut m = Merger::new(config(2, 6));
            for i in 0..4_000 {
                assert_eq!(m.offer(0, &at(i), i * MS / 8), Offer::First);
                assert_eq!(m.offer(1, &at(i), i * MS / 8 + 1), Offer::Copy);
            }
            m
        };
        for twice in [false, true] {
            let mut m = start();
            let mut now = 520 * MS;
            let mut followed = None;
            for i in 0..1_000 {
                now += MS / 8;
                let offer = m.offer(1, &at(1_500 + i), now);
                if offer == Offer::First {
                    followed = Some(i);
                    break;
                }
                if twice {
                    assert_eq!(m.offer(1, &at(1_500 + i), now), Offer::Copy);
                }
            }
            // 50 ms of 125 us packets.
            assert_eq!(followed, Some(399), "twice: {twice}");
            assert_eq!(m.counts().steps_back, 1);
            // The other leg follows too: nothing it had before counts.
            assert_eq!(m.offer(0, &at(1_900), now + 1), Offer::First);
            assert_eq!(m.offer(1, &at(1_900), now + 2), Offer::Copy);
            let [a, b] = [0, 1].map(|leg| m.leg_counts(leg));
            assert_eq!(a.reordered + a.lost, 0);
            // The restart is booked on the leg that brought it.
            assert_eq!((a.sequence_restarts, b.sequence_restarts), (0, 1));
        }
        let mut m = start();
        for n in 0..5_000 {
            let offer = m.offer(1, &at(1_500 + n % 300), 520 * MS + n * MS / 8);
            assert_eq!(offer, Offer::Copy, "{n}");
        }
    }

    /// Re-patched and joined again, a leg's new numbers need a run; not
    /// joined again, they are its path's sender restarting.
    #[test]
    fn a_leg_joined_again_has_to_bring_the_stream_again() {
        for rejoined in [false, true] {
            let mut m = Merger::new(config(2, 48));
            for i in 0..100 {
                m.offer(0, &packet(i), i * MS);
                m.offer(1, &packet(i), i * MS + 1);
            }
            if rejoined {
                m.note_rejoined(1);
            }
            let want = if rejoined {
                Offer::HeldBack
            } else {
                Offer::First
            };
            let mut other = packet(500);
            other[4..8].copy_from_slice(&7u32.to_be_bytes());
            assert_eq!(m.offer(1, &other, 120 * MS), want);
        }
    }

    /// Under [`Disagreement::Stop`] a copy with other bytes stops it, and
    /// what comes after is counted, not judged.
    #[test]
    fn a_stopped_merge_counts_what_it_refuses() {
        let mut m = Merger::new(MergeConfig {
            on_disagreement: Disagreement::Stop,
            ..config(2, 48)
        });
        m.offer(0, &packet(0), 0);
        let mut other = packet(0);
        other[20] ^= 1;
        m.offer(1, &other, 1);
        for i in 1..=3 {
            assert_eq!(m.offer(0, &packet(i), i * MS), Offer::Stopped);
        }
        assert_eq!(
            (m.counts().stopped, m.leg_state(0, 3 * MS)),
            (3, LegState::Disagrees)
        );
    }

    /// After 2^30 frames an epoch ends: what is in the table from before is
    /// still known as copies, and nothing is a restart.
    #[test]
    fn an_epoch_of_the_table_ends_without_a_word() {
        let mut m = Merger::new(config(2, 48));
        // On a ring's length at a time, both legs alike.
        let step = 600;
        for n in 0..40_000i64 {
            let i = n * step;
            assert_eq!(m.offer(0, &packet(i), i * MS), Offer::First, "{n}");
            assert_eq!(m.offer(1, &packet(i), i * MS + 1), Offer::Copy, "{n}");
        }
        assert_eq!(m.epoch, 2, "one at the start, one at 2^30");
        assert!(m.advanced < EPOCH_FRAMES);
        assert_eq!(m.counts().restarts, 0);
    }
}
