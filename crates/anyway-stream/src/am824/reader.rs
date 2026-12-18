// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Reads AM824 payloads: PCM out, or silence while an AES3 signal carries
//! data or has not yet said what it carries.

use std::sync::Arc;

use anyway_stream_proto::am824::Subframe;

use super::board::{FallbackReason, PairReason, PairState, StatusBoard};
use super::st337::{self, Preamble};
use super::status::{parity_ok, ChannelStatus};
use super::BLOCK_FRAMES;

/// Frames a signal waits at start for channel status before it plays
/// without (3 blocks: 12 ms at 48 kHz). Also the quiet time that releases a
/// data mute (rule 3 (ii) of the design).
pub const FALLBACK_FRAMES: u64 = 576;
/// Frames (by timestamp) after which a sequence that has shown no block
/// start of its own, while its partner has, follows its partner's again.
pub const DECAY_FRAMES: u64 = 384;
/// Frames an ST 337 match holds the mute after the last one, and the
/// window in which a second 16-bit-class match confirms the first (ST 337
/// 7.4 and Annex A).
pub const ST337_HOLD_FRAMES: u64 = 4096;
/// Consecutive frames of one validity value that set or clear a validity
/// hold.
const VALIDITY_RUN: u32 = BLOCK_FRAMES as u32;
/// Words of DATA24 kept per sequence: Pa and the four before it.
const HISTORY: usize = 5;
const BLOCK: u16 = BLOCK_FRAMES as u16;

/// What an [`Am824Reader`] counted. Counters only go up; `muted_pairs` is a
/// gauge.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Am824Counts {
    /// Channel-status blocks completed (192 frames from a block start to
    /// the next), whatever their CRCC.
    pub blocks: u64,
    /// Block starts of a sequence's own out of place: B where none was due,
    /// or 192 frames with none (each own-B episode once).
    pub block_misaligned: u64,
    /// Packets whose F bits do not match their positions (each packet's
    /// first word starts a frame, ST 2110-31 5.3 and 5.4).
    pub frame_misaligned: u64,
    /// Subframes whose parity is odd (AES3-3 4.9). Still played.
    pub parity_errors: u64,
    /// Subframes with the validity bit set (AES3-1 6.1).
    pub invalid_samples: u64,
    /// Professional blocks whose CRCC failed (AES3-2 5.5.11). Rejected.
    pub crc_errors: u64,
    /// Signal-frames muted because the signal carries data.
    pub data_frames: u64,
    /// ST 337 preambles that muted, or held the mute.
    pub st337_bursts: u64,
    /// 16-bit-class ST 337 preambles that were not confirmed.
    pub st337_unconfirmed: u64,
    /// Signals that played without channel status after waiting. Counted
    /// when the signal leaves "waiting" that way, even if new evidence
    /// mutes it again in the same packet and nothing of it is heard; it
    /// then plays without the start-up wait after a later release.
    pub fallbacks: u64,
    /// Signals muted now (a gauge, not a counter).
    pub muted_pairs: u64,
}

impl Am824Counts {
    /// Words in [`Am824Counts::words`].
    pub(crate) const WORDS: usize = 11;

    /// The counts as words, for publishing.
    pub(crate) fn words(&self) -> [u64; Self::WORDS] {
        [
            self.blocks,
            self.block_misaligned,
            self.frame_misaligned,
            self.parity_errors,
            self.invalid_samples,
            self.crc_errors,
            self.data_frames,
            self.st337_bursts,
            self.st337_unconfirmed,
            self.fallbacks,
            self.muted_pairs,
        ]
    }

    /// The counts from [`Am824Counts::words`].
    pub(crate) fn from_words(w: &[u64]) -> Am824Counts {
        Am824Counts {
            blocks: w[0],
            block_misaligned: w[1],
            frame_misaligned: w[2],
            parity_errors: w[3],
            invalid_samples: w[4],
            crc_errors: w[5],
            data_frames: w[6],
            st337_bursts: w[7],
            st337_unconfirmed: w[8],
            fallbacks: w[9],
            muted_pairs: w[10],
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Collection {
    bytes: [u8; 24],
    frames: u16,
    /// Started at a block start trusted for evidence.
    trusted: bool,
    /// Started at the sequence's own B.
    own: bool,
}

#[derive(Debug, Clone, Copy)]
struct Awaiting {
    preamble: Preamble,
    /// The extended sync came before Pa.
    extended: bool,
}

/// ST 337 state of one scope: a sequence (subframe mode) or a signal
/// (frame mode).
#[derive(Debug, Clone, Copy, Default)]
struct Bursts {
    /// Pa and Pb seen; Pc next.
    awaiting: Option<Awaiting>,
    /// The last match that muted (frames heard).
    hold_from: Option<u64>,
    /// The last 16-bit-class match (frames heard).
    last_weak: Option<u64>,
}

impl Bursts {
    fn holds(&self, heard: u64) -> bool {
        self.hold_from
            .is_some_and(|from| heard - from < ST337_HOLD_FRAMES)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Sequence {
    /// Follows its own B (set by the first B of its own; decays).
    own_b: bool,
    ever_own_b: bool,
    /// A borrowed alignment proved by a good block.
    validated: bool,
    /// Positions (by timestamp) of its last own B, and of any B.
    last_own_b: Option<u64>,
    last_b: Option<u64>,
    /// A missing B was counted in this own-B episode.
    missing_counted: bool,
    collection: Option<Collection>,
    /// Byte-0 evidence standing: a trusted block said "not PCM".
    non_audio: bool,
    /// ... and a good block confirmed it.
    verified: bool,
    /// When a trusted byte 0 last said "not PCM" (frames heard).
    last_non_audio: Option<u64>,
    /// A good block said "PCM" since the last evidence.
    good_audio: bool,
    run_invalid: bool,
    run: u32,
    validity_hold: bool,
    history: [u32; HISTORY],
    history_len: usize,
    bursts: Bursts,
    blocks: u64,
}

impl Sequence {
    fn push(&mut self, word: u32) {
        self.history.copy_within(1.., 0);
        self.history[HISTORY - 1] = word;
        self.history_len = (self.history_len + 1).min(HISTORY);
    }

    /// The last `n` words before the newest `skip` all quiet.
    fn quiet_before(&self, skip: usize, n: usize) -> bool {
        self.history_len >= skip + n
            && self.history[HISTORY - skip - n..HISTORY - skip]
                .iter()
                .all(|&w| st337::quiet(w))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Waiting,
    /// Playing; `Some` when after a fallback.
    Playing(Option<FallbackReason>),
}

#[derive(Debug, Clone, Copy)]
struct Pair {
    mode: Mode,
    /// Muted for data, until released (rule 3).
    data_mute: bool,
    data_reason: PairState,
    saw_b: bool,
    complete: bool,
    /// A complete block's CRCC failed.
    crc_failed: bool,
    cut: bool,
    misaligned: bool,
    /// Frame mode.
    bursts: Bursts,
    unconfirmed_until: Option<u64>,
    /// When a validity or ST 337 hold last stood (frames heard).
    last_hold: Option<u64>,
    /// The state last published, without its time.
    published: Option<u64>,
    muted: bool,
    muted_in_packet: bool,
}

impl Default for Pair {
    fn default() -> Pair {
        Pair {
            mode: Mode::Waiting,
            data_mute: false,
            data_reason: PairState::waiting(),
            saw_b: false,
            complete: false,
            crc_failed: false,
            cut: false,
            misaligned: false,
            bursts: Bursts::default(),
            unconfirmed_until: None,
            last_hold: None,
            published: None,
            muted: true,
            muted_in_packet: true,
        }
    }
}

/// Reads the AM824 payloads of one stream (SMPTE ST 2110-31) into PCM,
/// failing closed: an AES3 signal plays only once its channel status says
/// linear PCM (AES3-2 5.5.0), or after waiting [`FALLBACK_FRAMES`] with no
/// sign of data, and is muted at once by any sign of data: channel status
/// saying "not PCM", 192 frames of validity bits set (AES3-1 6.1), or an
/// SMPTE ST 337 burst preamble.
///
/// Driven by timestamps: a packet that continues the last in sequence
/// advances the state; one further on is a gap (partial blocks are
/// dropped, the lost time counts); one behind (a duplicate, a reordered or
/// late packet, a repair) is decoded under the current mute and changes no
/// state and no counter, except that a preamble in it refreshes an ST 337
/// hold that already stands (it never starts one). [`Am824Reader::reset`] starts again, muted, for a
/// sender that restarted.
///
/// Each sequence (subframe 1 or 2 of an AES3 signal) follows its own block
/// starts once it has shown one, and its partner's otherwise, as AES3
/// puts B on subframe 1 only (AES3-3 clause 8, AES3-2 5.2). A sequence
/// whose own B stops while its partner's goes on follows its partner again
/// after [`DECAY_FRAMES`]. Channel status is collected per sequence and
/// published on a [`StatusBoard`], with each signal's state.
///
/// Muting is per signal: data in either sequence mutes both. `read`
/// allocates nothing.
pub struct Am824Reader {
    channels: usize,
    board: Arc<StatusBoard>,
    sequences: Box<[Sequence]>,
    pairs: Box<[Pair]>,
    /// The timestamp after the last in-sequence packet.
    expected: Option<u32>,
    /// Frames since the start or the last reset, by timestamp: lost time
    /// counts.
    pos: u64,
    /// Frames heard in sequence since then: lost time does not count.
    heard: u64,
    counts: Am824Counts,
}

impl Am824Reader {
    /// A reader for `channels` subframe sequences, publishing on `board`.
    ///
    /// # Panics
    ///
    /// If `channels` is 0, or `board` is not for `channels` sequences.
    pub fn new(channels: u16, board: Arc<StatusBoard>) -> Am824Reader {
        assert!(channels > 0, "an AM824 stream has subframe sequences");
        assert_eq!(
            board.sequences(),
            channels as usize,
            "a board for the stream"
        );
        let channels = channels as usize;
        let mut reader = Am824Reader {
            channels,
            board,
            sequences: vec![Sequence::default(); channels].into_boxed_slice(),
            pairs: vec![Pair::default(); channels.div_ceil(2)].into_boxed_slice(),
            expected: None,
            pos: 0,
            heard: 0,
            counts: Am824Counts::default(),
        };
        reader.publish_pairs(true);
        reader.counts.muted_pairs = reader.pairs.len() as u64;
        reader
    }

    /// What was counted.
    pub fn counts(&self) -> Am824Counts {
        self.counts
    }

    /// The board this reader publishes on.
    pub fn board(&self) -> &Arc<StatusBoard> {
        &self.board
    }

    /// Forgets the stream, for a sender that restarted: every signal is
    /// muted again until its channel status says PCM. Counters are kept.
    pub fn reset(&mut self) {
        for s in self.sequences.iter_mut() {
            *s = Sequence {
                blocks: s.blocks,
                ..Sequence::default()
            };
        }
        self.pairs.fill(Pair::default());
        self.expected = None;
        self.pos = 0;
        self.heard = 0;
        self.publish_pairs(true);
        self.counts.muted_pairs = self.pairs.len() as u64;
    }

    /// Reads one packet's payload, whose first frame has RTP timestamp
    /// `timestamp`, into `out` (interleaved, `channels` a frame): as many
    /// whole frames as both hold. A muted signal's samples are written as
    /// silence; so is the whole packet of a signal muted at any frame of
    /// it. Returns the samples written.
    pub fn read(&mut self, timestamp: u32, payload: &[u8], out: &mut [f32]) -> usize {
        let channels = self.channels;
        let frames = (payload.len() / (4 * channels)).min(out.len() / channels);
        if frames == 0 {
            return 0;
        }
        let words = &payload.as_chunks::<4>().0[..frames * channels];
        let out = &mut out[..frames * channels];
        let in_sequence = match self.expected {
            None => true,
            Some(expected) => {
                let ahead = timestamp.wrapping_sub(expected) as i32;
                if ahead > 0 {
                    self.gap(ahead as u64);
                }
                ahead >= 0
            }
        };
        if !in_sequence {
            self.out_of_sequence(words, frames, out);
            return out.len();
        }
        self.expected = Some(timestamp.wrapping_add(frames as u32));
        for pair in self.pairs.iter_mut() {
            pair.muted_in_packet = pair.muted;
        }
        let mut f_wrong = false;
        for frame in 0..frames {
            let row = &words[frame * channels..][..channels];
            f_wrong |= self.frame(row, &mut out[frame * channels..][..channels]);
        }
        if f_wrong {
            self.counts.frame_misaligned += 1;
        }
        // Muted from the packet that brought the evidence, and until the
        // packet that releases it is over.
        for (s, sample) in out.iter_mut().enumerate() {
            if self.pairs[s % channels / 2].muted_in_packet {
                *sample = 0.0;
            }
        }
        self.publish_pairs(false);
        self.counts.muted_pairs = self.pairs.iter().filter(|p| p.muted).count() as u64;
        out.len()
    }

    /// Reads a packet that is not part of the stream being followed: a
    /// straggler from before a sender's restart, whatever its timestamp.
    /// Every sample is written as +0.0, never decoded: the mute in force
    /// is the followed stream's and says nothing of what the old one
    /// carried. Nothing else changes: no position, block, channel status,
    /// ST 337 hold, mute or counter. Returns the samples written.
    pub fn read_stale(&mut self, payload: &[u8], out: &mut [f32]) -> usize {
        let channels = self.channels;
        let frames = (payload.len() / (4 * channels)).min(out.len() / channels);
        let out = &mut out[..frames * channels];
        out.fill(0.0);
        out.len()
    }

    /// `words` into `out`, a muted signal's as silence.
    fn decode_under_mute(&self, words: &[[u8; 4]], out: &mut [f32]) {
        let channels = self.channels;
        for (at, (word, sample)) in words.iter().zip(out.iter_mut()).enumerate() {
            *sample = if self.pairs[at % channels / 2].muted {
                0.0
            } else {
                pcm(Subframe::from_bytes(*word))
            };
        }
    }

    /// A packet behind the stream: decoded under the current mute, and
    /// scanned for ST 337 preambles within itself, which may refresh a
    /// standing hold but never start one.
    fn out_of_sequence(&mut self, words: &[[u8; 4]], frames: usize, out: &mut [f32]) {
        let channels = self.channels;
        self.decode_under_mute(words, out);
        let heard = self.heard;
        let data = |frame: usize, s: usize| Subframe::from_bytes(words[frame * channels + s]).data;
        for s in 0..channels {
            if !self.sequences[s].bursts.holds(heard) {
                continue;
            }
            let found = (0..frames.saturating_sub(2)).any(|f| {
                st337::classify(data(f, s), data(f + 1, s))
                    .is_some_and(|p| st337::data_mode(data(f + 2, s)) == p.mode)
            });
            if found {
                self.sequences[s].bursts.hold_from = Some(heard);
            }
        }
        for k in 0..channels / 2 {
            if !self.pairs[k].bursts.holds(heard) {
                continue;
            }
            let (a, b) = (2 * k, 2 * k + 1);
            let found = (0..frames.saturating_sub(1)).any(|f| {
                st337::classify(data(f, a), data(f, b))
                    .is_some_and(|p| st337::data_mode(data(f + 1, a)) == p.mode)
            });
            if found {
                self.pairs[k].bursts.hold_from = Some(heard);
            }
        }
    }

    /// Timestamps skipped `frames` ahead: partial blocks and preamble
    /// carries are dropped; the time counts as passing. Validity runs are
    /// neither broken nor advanced.
    fn gap(&mut self, frames: u64) {
        self.pos += frames;
        for (s, seq) in self.sequences.iter_mut().enumerate() {
            if seq.collection.take().is_some() {
                self.pairs[s / 2].cut = true;
            }
            seq.history_len = 0;
            seq.bursts.awaiting = None;
        }
        for pair in self.pairs.iter_mut() {
            pair.bursts.awaiting = None;
        }
    }

    /// One frame in sequence: `row` is its words, one per sequence.
    /// Returns whether an F bit is out of place.
    fn frame(&mut self, row: &[[u8; 4]], out: &mut [f32]) -> bool {
        let pos = self.pos;
        let channels = self.channels;
        let mut f_wrong = false;

        // The words alone: parity, validity, F, and who has B.
        for (s, word) in row.iter().enumerate() {
            let w = Subframe::from_bytes(*word);
            if !parity_ok(w) {
                self.counts.parity_errors += 1;
            }
            if w.validity {
                self.counts.invalid_samples += 1;
            }
            f_wrong |= w.frame_start != (s.is_multiple_of(2));
            let seq = &mut self.sequences[s];
            if w.validity == seq.run_invalid {
                seq.run = seq.run.saturating_add(1);
            } else {
                seq.run_invalid = w.validity;
                seq.run = 1;
            }
            if seq.run >= VALIDITY_RUN {
                if seq.run_invalid && !seq.validity_hold {
                    seq.good_audio = false;
                }
                seq.validity_hold = seq.run_invalid;
            }
            if w.block_start {
                seq.last_b = Some(pos);
                self.pairs[s / 2].saw_b = true;
            }
        }

        // Block starts and channel status.
        for (s, word) in row.iter().enumerate() {
            let w = Subframe::from_bytes(*word);
            let partner = (s ^ 1 < channels).then_some(s ^ 1);
            let partner_b = partner.is_some_and(|q| row[q][0] & 0x20 != 0);
            let partner_last_b = partner.and_then(|q| self.sequences[q].last_b);
            self.block(s, w, partner, partner_b, partner_last_b);
        }

        // ST 337: frame mode first, from the history before this frame.
        for k in 0..channels / 2 {
            let (a, b) = (2 * k, 2 * k + 1);
            let pa = Subframe::from_bytes(row[a]).data;
            let pb = Subframe::from_bytes(row[b]).data;
            if let Some(awaiting) = self.pairs[k].bursts.awaiting.take() {
                if st337::data_mode(pa) == awaiting.preamble.mode {
                    self.matched(None, k, awaiting);
                }
            } else if let Some(preamble) = st337::classify(pa, pb) {
                let extended =
                    self.sequences[a].quiet_before(0, 2) && self.sequences[b].quiet_before(0, 2);
                self.pairs[k].bursts.awaiting = Some(Awaiting { preamble, extended });
            }
        }
        for (s, word) in row.iter().enumerate() {
            let data = Subframe::from_bytes(*word).data;
            let seq = &mut self.sequences[s];
            let mut matched = None;
            if let Some(awaiting) = seq.bursts.awaiting.take() {
                if st337::data_mode(data) == awaiting.preamble.mode {
                    matched = Some(awaiting);
                }
            } else if seq.history_len >= 1 {
                let pa = seq.history[HISTORY - 1];
                if let Some(preamble) = st337::classify(pa, data) {
                    let extended = seq.quiet_before(1, 4);
                    seq.bursts.awaiting = Some(Awaiting { preamble, extended });
                }
            }
            seq.push(data);
            if let Some(awaiting) = matched {
                self.matched(Some(s), s / 2, awaiting);
            }
        }

        // Each signal's mute.
        for k in 0..self.pairs.len() {
            self.evaluate(k);
        }
        for (s, (word, sample)) in row.iter().zip(out.iter_mut()).enumerate() {
            let pair = &mut self.pairs[s / 2];
            pair.muted_in_packet |= pair.muted;
            *sample = if pair.muted {
                0.0
            } else {
                pcm(Subframe::from_bytes(*word))
            };
        }
        for pair in self.pairs.iter() {
            if pair.data_mute {
                self.counts.data_frames += 1;
            }
        }
        self.pos += 1;
        self.heard += 1;
        f_wrong
    }

    /// Sequence `s`'s block start in this frame, and its channel status.
    fn block(
        &mut self,
        s: usize,
        w: Subframe,
        partner: Option<usize>,
        partner_b: bool,
        partner_last_b: Option<u64>,
    ) {
        let (pos, heard) = (self.pos, self.heard);
        let seq = &mut self.sequences[s];
        let pair = &mut self.pairs[s / 2];
        // Decay: no B of its own for two blocks while the partner's go on.
        let decayed = seq.own_b
            && seq.last_own_b.is_some_and(|own| {
                pos - own >= DECAY_FRAMES && partner_last_b.is_some_and(|b| b > own)
            });
        if decayed {
            seq.own_b = false;
            seq.validated = false;
            seq.collection = None;
            if !seq.missing_counted {
                self.counts.block_misaligned += 1;
            }
            seq.missing_counted = false;
        }
        if w.block_start {
            if !seq.own_b {
                // Its own block starts from now: a new source.
                seq.own_b = true;
                seq.ever_own_b = true;
                seq.validated = false;
                seq.collection = None;
            }
            seq.last_own_b = Some(pos);
            seq.missing_counted = false;
        }
        let start = if seq.own_b { w.block_start } else { partner_b };
        if start {
            if let Some(c) = seq.collection.take() {
                if c.frames == BLOCK {
                    finish(s, c, seq, pair, &self.board, &mut self.counts, heard);
                } else {
                    // B where none was due.
                    pair.misaligned = true;
                    if c.own {
                        self.counts.block_misaligned += 1;
                    }
                }
            }
            // Trusted for evidence: its own start, or subframe 2 that has
            // never shown one following subframe 1's (conforming AES3), or
            // an alignment a good block proved.
            let trusted =
                seq.own_b || (s % 2 == 1 && partner.is_some() && !seq.ever_own_b) || seq.validated;
            seq.collection = Some(Collection {
                bytes: [0; 24],
                frames: 0,
                trusted,
                own: seq.own_b,
            });
        } else if let Some(c) = seq.collection.filter(|c| c.frames == BLOCK) {
            // 192 frames and no block start.
            seq.collection = None;
            pair.misaligned = true;
            if c.own {
                self.counts.block_misaligned += 1;
                seq.missing_counted = true;
            }
        }
        if let Some(c) = &mut seq.collection {
            let n = c.frames as usize;
            if w.channel_status {
                c.bytes[n / 8] |= 1 << (n % 8);
            }
            c.frames += 1;
            if c.frames == 8 && c.trusted && c.bytes[0] & 0x02 != 0 {
                // Byte 0 says "not PCM": evidence at once, provisional
                // until the block completes, kept whatever its CRCC.
                seq.non_audio = true;
                seq.good_audio = false;
                seq.last_non_audio = Some(heard);
            }
        }
    }

    /// A plausible ST 337 preamble (Pa, Pb, Pc) in `sequence` (subframe
    /// mode) or in signal `k`'s frames (frame mode, `None`).
    fn matched(&mut self, sequence: Option<usize>, k: usize, awaiting: Awaiting) {
        let heard = self.heard;
        let bursts = match sequence {
            Some(s) => &mut self.sequences[s].bursts,
            None => &mut self.pairs[k].bursts,
        };
        let weak = !awaiting.preamble.strong;
        let confirmed = !weak
            || awaiting.extended
            || bursts
                .last_weak
                .is_some_and(|last| heard - last < ST337_HOLD_FRAMES);
        if weak {
            bursts.last_weak = Some(heard);
        }
        if confirmed {
            bursts.hold_from = Some(heard);
            self.counts.st337_bursts += 1;
            match sequence {
                Some(s) => self.sequences[s].good_audio = false,
                None => {
                    for s in [2 * k, 2 * k + 1] {
                        self.sequences[s].good_audio = false;
                    }
                }
            }
        } else {
            self.counts.st337_unconfirmed += 1;
            self.pairs[k].unconfirmed_until = Some(heard + ST337_HOLD_FRAMES);
        }
    }

    /// Signal `k`'s mute after this frame (rules 1 to 4 of the design).
    fn evaluate(&mut self, k: usize) {
        let (pos, heard) = (self.pos, self.heard);
        let members = 2 * k..(2 * k + 2).min(self.channels);
        let pair = &mut self.pairs[k];
        let seqs = &mut self.sequences[members];
        let seq_hold = |s: &Sequence| s.validity_hold || s.bursts.holds(heard);
        let holds = pair.bursts.holds(heard) || seqs.iter().any(seq_hold);
        if holds {
            pair.last_hold = Some(heard);
        }
        let byte_0 = seqs.iter().any(|s| s.non_audio);
        if byte_0 || holds {
            if !pair.data_mute {
                pair.data_mute = true;
            }
            pair.data_reason = data_reason(pair, seqs, heard);
        }
        let all_audio = seqs.iter().all(|s| s.good_audio);
        if pair.data_mute && !holds {
            let last = seqs
                .iter()
                .filter_map(|s| s.last_non_audio)
                .chain(pair.last_hold)
                .max();
            if all_audio && !byte_0 {
                // (i) a good "audio" block in every sequence.
                pair.data_mute = false;
            } else if last.is_none_or(|last| heard - last >= FALLBACK_FRAMES) {
                // (ii) quiet for 576 frames.
                for s in seqs.iter_mut() {
                    s.non_audio = false;
                    s.verified = false;
                }
                pair.data_mute = false;
            }
        }
        if !pair.data_mute {
            if all_audio {
                pair.mode = Mode::Playing(None);
            } else if pair.mode == Mode::Waiting && pos + 1 >= FALLBACK_FRAMES {
                let reason = if !pair.saw_b {
                    FallbackReason::NoBlockStart
                } else if pair.crc_failed {
                    FallbackReason::CrcFailing
                } else if pair.complete {
                    FallbackReason::BlocksUnusable
                } else if pair.cut {
                    FallbackReason::BlocksIncomplete
                } else {
                    FallbackReason::BlocksMisaligned
                };
                pair.mode = Mode::Playing(Some(reason));
                self.counts.fallbacks += 1;
            }
        }
        pair.muted = pair.data_mute || pair.mode == Mode::Waiting;
    }

    /// Publishes each signal's state that changed (all of them if `all`).
    fn publish_pairs(&mut self, all: bool) {
        let (pos, heard) = (self.pos, self.heard);
        for (k, pair) in self.pairs.iter_mut().enumerate() {
            let mut state = if pair.data_mute {
                pair.data_reason
            } else {
                PairState::waiting()
            };
            if !pair.data_mute {
                state.reason = match pair.mode {
                    Mode::Waiting => PairReason::Waiting,
                    Mode::Playing(None) => PairReason::Audio,
                    Mode::Playing(Some(reason)) => PairReason::Fallback(reason),
                };
            }
            state.unconfirmed_st337 = pair.unconfirmed_until.is_some_and(|u| heard < u);
            let code = state.code();
            if all || pair.published != Some(code) {
                pair.published = Some(code);
                state.changed_at = pos;
                self.board.set_pair(k, &state);
            }
        }
    }
}

/// The reason a signal is muted for data.
fn data_reason(pair: &Pair, seqs: &[Sequence], heard: u64) -> PairState {
    let evidence = |s: &Sequence| s.non_audio || s.validity_hold || s.bursts.holds(heard);
    let mut state = PairState::waiting();
    let frame_mode = pair.bursts.holds(heard);
    if let [a, b] = seqs {
        if !frame_mode && evidence(a) != evidence(b) {
            let (data, other, index) = if evidence(a) { (a, b, 0) } else { (b, a, 1) };
            if other.good_audio {
                state.reason = PairReason::PartnerCarriesData;
                state.data_sequence = Some(index);
                state.subframe_mode = data.bursts.holds(heard);
                return state;
            }
        }
    }
    state.reason = if frame_mode || seqs.iter().any(|s| s.bursts.holds(heard)) {
        PairReason::St337
    } else if seqs.iter().any(|s| s.validity_hold) {
        PairReason::NonAudioValidity
    } else if seqs.iter().any(|s| s.non_audio && s.verified) {
        PairReason::NonAudio
    } else {
        PairReason::NonAudioUnverified
    };
    state
}

/// A block of 192 frames, B-aligned at both ends: counted, published, and
/// if good (its CRCC did not fail, and its alignment was trusted or the
/// CRCC proves it), taken as what the sequence carries.
#[allow(clippy::too_many_arguments)]
fn finish(
    s: usize,
    c: Collection,
    seq: &mut Sequence,
    pair: &mut Pair,
    board: &StatusBoard,
    counts: &mut Am824Counts,
    heard: u64,
) {
    counts.blocks += 1;
    pair.complete = true;
    seq.blocks += 1;
    let status = ChannelStatus(c.bytes);
    let crc = status.crc_ok();
    if crc == Some(false) {
        counts.crc_errors += 1;
        pair.crc_failed = true;
    }
    board.publish(s, &status, c.own, seq.blocks);
    let proved = crc == Some(true);
    if proved {
        seq.validated = true;
    }
    if crc == Some(false) || !(c.trusted || proved) {
        // Rejected (AES3-2 5.3.3), or an alignment not yet trusted.
        return;
    }
    if status.non_audio() {
        seq.non_audio = true;
        seq.verified = true;
        seq.good_audio = false;
        seq.last_non_audio = Some(heard);
    } else {
        seq.good_audio = true;
        seq.non_audio = false;
        seq.verified = false;
    }
}

/// DATA24 as a sample, as L24 is read.
fn pcm(w: Subframe) -> f32 {
    w.sample() as f32 / 8_388_608.0
}

#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
