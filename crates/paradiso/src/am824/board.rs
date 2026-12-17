// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! AM824 receive state published for other threads: each subframe
//! sequence's last channel-status block, and each AES3 signal's mute state.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use super::status::ChannelStatus;
use crate::ring::Snapshot;

const ORDER: Ordering = Ordering::SeqCst;

/// Flags word of a sequence's slot.
const PUBLISHED: u64 = 1;
const CRC_CHECKED: u64 = 1 << 1;
const CRC_OK: u64 = 1 << 2;
const OWN_B: u64 = 1 << 3;
const BLOCK_SHIFT: u32 = 8;

/// Why a fallback let an AES3 signal play without channel status (the
/// first that applies). See [`PairReason::Fallback`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// No block start (B) was seen on the signal.
    NoBlockStart,
    /// Block starts were seen, but every block ended misaligned.
    BlocksMisaligned,
    /// Block starts were seen, but each block was cut by lost packets.
    BlocksIncomplete,
    /// Complete blocks came, but their CRCC failed (AES3-2 5.5.11).
    CrcFailing,
    /// Complete blocks came, none failing its CRCC, but none could decide:
    /// their alignment was borrowed and unproved (no CRCC, as in consumer
    /// mode), or only one subframe's said linear PCM.
    BlocksUnusable,
}

/// Whether an AES3 signal (a pair of subframe sequences) plays, and why.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairReason {
    /// Playing: both sequences delivered a good block saying linear PCM.
    Audio,
    /// Muted at start (or after a reset) until channel status says audio,
    /// for at most 576 frames.
    Waiting,
    /// Muted: a good block says the signal is not linear PCM (AES3-2 5.5.0).
    NonAudio,
    /// Muted: a block not (yet) verified by its CRCC says not linear PCM.
    NonAudioUnverified,
    /// Muted: the validity bit was 1 in every subframe of 192 frames
    /// running (AES3-1 6.1).
    NonAudioValidity,
    /// Muted: an SMPTE ST 337 data burst preamble.
    St337,
    /// Muted: one sequence carries data, and the other (PCM) is muted with
    /// it, muting being per signal. [`PairState::data_sequence`] names the
    /// one with data.
    PartnerCarriesData,
    /// Playing without channel status, after waiting 576 frames.
    Fallback(FallbackReason),
}

/// An AES3 signal's state, as last published: one word, stored on every
/// change.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairState {
    /// Whether it plays, and why.
    pub reason: PairReason,
    /// For [`PairReason::PartnerCarriesData`]: which of the signal's two
    /// sequences carries the data, 0 (subframe 1) or 1 (subframe 2).
    pub data_sequence: Option<u8>,
    /// For [`PairReason::PartnerCarriesData`]: an ST 337 match in subframe
    /// mode is part of the evidence.
    pub subframe_mode: bool,
    /// A 16-bit-class ST 337 preamble was seen in the last 4096 frames but
    /// not confirmed, so it did not mute.
    pub unconfirmed_st337: bool,
    /// The frame (counted from the stream's start or last reset, by
    /// timestamp) at which this state was set.
    pub changed_at: u64,
}

impl PairState {
    /// Whether the signal is muted.
    pub fn muted(&self) -> bool {
        !matches!(self.reason, PairReason::Audio | PairReason::Fallback(_))
    }

    pub(crate) fn code(&self) -> u64 {
        let reason = match self.reason {
            PairReason::Waiting => 0,
            PairReason::Audio => 1,
            PairReason::NonAudio => 2,
            PairReason::NonAudioUnverified => 3,
            PairReason::NonAudioValidity => 4,
            PairReason::St337 => 5,
            PairReason::PartnerCarriesData => 6,
            PairReason::Fallback(FallbackReason::NoBlockStart) => 7,
            PairReason::Fallback(FallbackReason::BlocksMisaligned) => 8,
            PairReason::Fallback(FallbackReason::BlocksIncomplete) => 9,
            PairReason::Fallback(FallbackReason::CrcFailing) => 10,
            PairReason::Fallback(FallbackReason::BlocksUnusable) => 11,
        };
        let data = match self.data_sequence {
            Some(s) => 1 << 8 | u64::from(s & 1) << 9,
            None => 0,
        };
        reason
            | data
            | u64::from(self.subframe_mode) << 10
            | u64::from(self.unconfirmed_st337) << 11
    }

    fn from_word(word: u64) -> PairState {
        let reason = match word & 0xff {
            1 => PairReason::Audio,
            2 => PairReason::NonAudio,
            3 => PairReason::NonAudioUnverified,
            4 => PairReason::NonAudioValidity,
            5 => PairReason::St337,
            6 => PairReason::PartnerCarriesData,
            7 => PairReason::Fallback(FallbackReason::NoBlockStart),
            8 => PairReason::Fallback(FallbackReason::BlocksMisaligned),
            9 => PairReason::Fallback(FallbackReason::BlocksIncomplete),
            10 => PairReason::Fallback(FallbackReason::CrcFailing),
            11 => PairReason::Fallback(FallbackReason::BlocksUnusable),
            _ => PairReason::Waiting,
        };
        PairState {
            reason,
            data_sequence: (word & 1 << 8 != 0).then_some((word >> 9 & 1) as u8),
            subframe_mode: word & 1 << 10 != 0,
            unconfirmed_st337: word & 1 << 11 != 0,
            changed_at: word >> 16,
        }
    }

    pub(crate) fn waiting() -> PairState {
        PairState {
            reason: PairReason::Waiting,
            data_sequence: None,
            subframe_mode: false,
            unconfirmed_st337: false,
            changed_at: 0,
        }
    }
}

/// A subframe sequence's last complete channel-status block.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceStatus {
    /// The block's 24 bytes, as received.
    pub status: ChannelStatus,
    /// Its CRCC check: `Some` in professional mode only. A block whose
    /// CRCC failed is rejected (AES3-2 5.3.3): it is shown, but is not
    /// valid status and has decided nothing.
    pub crc_ok: Option<bool>,
    /// Whether the sequence followed its own block starts (B) for it,
    /// rather than its partner's.
    pub own_block_start: bool,
    /// How many blocks the sequence has completed: this is the latest.
    pub block: u64,
}

impl SequenceStatus {
    /// Whether the block is valid status: its CRCC did not fail.
    pub fn valid(&self) -> bool {
        self.crc_ok != Some(false)
    }
}

/// The AM824 state of one stream, shared between its receiver (the only
/// writer) and any number of [`StatusReader`]s. Allocated once, when the
/// stream's receiver is made; publishing allocates nothing, takes no lock
/// and never waits.
pub struct StatusBoard {
    /// Per subframe sequence: the block's three words and a flags word.
    slots: Box<[Snapshot<4>]>,
    /// Per AES3 signal: [`PairState`] as one word.
    pairs: Box<[AtomicU64]>,
    retired: AtomicBool,
}

impl StatusBoard {
    /// A board for `channels` subframe sequences: `channels.div_ceil(2)`
    /// AES3 signals (a last sequence on its own is a signal of one).
    pub fn new(channels: u16) -> StatusBoard {
        let channels = channels as usize;
        StatusBoard {
            slots: (0..channels).map(|_| Snapshot::new([0; 4])).collect(),
            pairs: (0..channels.div_ceil(2))
                .map(|_| AtomicU64::new(PairState::waiting().code()))
                .collect(),
            retired: AtomicBool::new(false),
        }
    }

    /// Subframe sequences on the board.
    pub fn sequences(&self) -> usize {
        self.slots.len()
    }

    /// AES3 signals on the board.
    pub fn pairs(&self) -> usize {
        self.pairs.len()
    }

    /// Marks the board as no longer written: its stream was described
    /// again and has a new receiver, with a new board.
    pub fn retire(&self) {
        self.retired.store(true, ORDER);
    }

    /// Whether [`StatusBoard::retire`] was called.
    pub fn is_retired(&self) -> bool {
        self.retired.load(ORDER)
    }

    pub(crate) fn publish(&self, sequence: usize, status: &ChannelStatus, own_b: bool, block: u64) {
        let Some(slot) = self.slots.get(sequence) else {
            return;
        };
        let mut words = [0u64; 4];
        for (word, bytes) in words.iter_mut().zip(status.0.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        let crc = match status.crc_ok() {
            Some(true) => CRC_CHECKED | CRC_OK,
            Some(false) => CRC_CHECKED,
            None => 0,
        };
        words[3] = PUBLISHED | crc | if own_b { OWN_B } else { 0 } | block << BLOCK_SHIFT;
        slot.write(words);
    }

    pub(crate) fn set_pair(&self, pair: usize, state: &PairState) {
        if let Some(cell) = self.pairs.get(pair) {
            cell.store(state.code() | state.changed_at << 16, ORDER);
        }
    }

    fn status(words: [u64; 4]) -> Option<SequenceStatus> {
        let flags = words[3];
        if flags & PUBLISHED == 0 {
            return None;
        }
        let mut bytes = [0u8; 24];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *chunk = word.to_le_bytes();
        }
        Some(SequenceStatus {
            status: ChannelStatus(bytes),
            crc_ok: (flags & CRC_CHECKED != 0).then_some(flags & CRC_OK != 0),
            own_block_start: flags & OWN_B != 0,
            block: flags >> BLOCK_SHIFT,
        })
    }
}

/// Reads a stream's [`StatusBoard`] from any thread, without its receiver
/// and without a lock. Cloned freely; the board lives as long as its
/// receiver or any reader.
///
/// Reading never allocates or frees, but dropping the last reader after
/// the receiver is gone frees the board: on a real-time thread, drop
/// readers (or hand them off) outside the real-time loop.
#[derive(Clone)]
pub struct StatusReader(Arc<StatusBoard>);

impl StatusReader {
    /// A reader of `board`.
    pub fn new(board: Arc<StatusBoard>) -> StatusReader {
        StatusReader(board)
    }

    /// Subframe sequences in the stream.
    pub fn sequences(&self) -> usize {
        self.0.sequences()
    }

    /// AES3 signals in the stream.
    pub fn pairs(&self) -> usize {
        self.0.pairs()
    }

    /// Sequence `sequence`'s last complete block, or `None` if it has
    /// completed none, the sequence does not exist, or a block is being
    /// published this instant. Never waits: for a real-time thread.
    pub fn try_read(&self, sequence: usize) -> Option<SequenceStatus> {
        let slot = self.0.slots.get(sequence)?;
        StatusBoard::status(slot.try_read()?)
    }

    /// As [`StatusReader::try_read`], but waits out a block being
    /// published (yielding), so `None` only when there is no block.
    pub fn read(&self, sequence: usize) -> Option<SequenceStatus> {
        let slot = self.0.slots.get(sequence)?;
        StatusBoard::status(slot.read())
    }

    /// AES3 signal `pair`'s state: one atomic load.
    ///
    /// # Panics
    ///
    /// If `pair` is not below [`StatusReader::pairs`].
    pub fn pair(&self, pair: usize) -> PairState {
        PairState::from_word(self.0.pairs[pair].load(ORDER))
    }

    /// Whether the board is no longer written: its session ended or
    /// stopped (a stream described again gets a new session, with a new
    /// receiver and board). Fetch a new reader from the new session.
    pub fn is_retired(&self) -> bool {
        self.0.is_retired()
    }

    pub(crate) fn retire(&self) {
        self.0.retire();
    }
}

impl std::fmt::Debug for StatusReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusReader")
            .field("sequences", &self.sequences())
            .field("retired", &self.is_retired())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_and_a_pair_state_round_trip() {
        let board = Arc::new(StatusBoard::new(3));
        let reader = StatusReader::new(board.clone());
        assert_eq!((reader.sequences(), reader.pairs()), (3, 2));
        assert_eq!(reader.try_read(0), None, "nothing published yet");
        assert_eq!(reader.read(5), None);
        assert_eq!(reader.pair(1), PairState::waiting());
        assert!(reader.pair(1).muted());

        let status = ChannelStatus::professional_pcm(48_000).unwrap();
        board.publish(2, &status, true, 7);
        let got = reader.read(2).unwrap();
        assert_eq!(
            (got.status, got.crc_ok, got.own_block_start, got.block),
            (status, Some(true), true, 7)
        );
        assert!(got.valid());
        let mut bad = status;
        bad.0[23] ^= 0x10;
        board.publish(0, &bad, false, 1);
        let got = reader.try_read(0).unwrap();
        assert_eq!((got.crc_ok, got.valid()), (Some(false), false));
        let consumer = ChannelStatus([0x02; 24]);
        board.publish(1, &consumer, false, 2);
        assert_eq!(reader.read(1).unwrap().crc_ok, None);

        for (reason, data_sequence, subframe_mode) in [
            (PairReason::Audio, None, false),
            (PairReason::NonAudio, None, false),
            (PairReason::NonAudioUnverified, None, false),
            (PairReason::NonAudioValidity, None, false),
            (PairReason::St337, None, false),
            (PairReason::PartnerCarriesData, Some(1), true),
            (PairReason::PartnerCarriesData, Some(0), false),
            (
                PairReason::Fallback(FallbackReason::NoBlockStart),
                None,
                false,
            ),
            (
                PairReason::Fallback(FallbackReason::BlocksMisaligned),
                None,
                false,
            ),
            (
                PairReason::Fallback(FallbackReason::BlocksIncomplete),
                None,
                false,
            ),
            (
                PairReason::Fallback(FallbackReason::CrcFailing),
                None,
                false,
            ),
            (
                PairReason::Fallback(FallbackReason::BlocksUnusable),
                None,
                false,
            ),
            (PairReason::Waiting, None, false),
        ] {
            let state = PairState {
                reason,
                data_sequence,
                subframe_mode,
                unconfirmed_st337: true,
                changed_at: (1 << 47) + 5,
            };
            board.set_pair(1, &state);
            assert_eq!(reader.pair(1), state);
            assert_eq!(
                state.muted(),
                !matches!(reason, PairReason::Audio | PairReason::Fallback(_))
            );
        }
        assert!(!reader.is_retired());
        board.retire();
        assert!(reader.is_retired());
    }

    /// A writer publishing blocks as fast as it can and a reader using
    /// `try_read`: every block read is whole, one of those written.
    #[test]
    fn a_concurrent_reader_never_sees_a_torn_block() {
        let board = Arc::new(StatusBoard::new(2));
        let reader = StatusReader::new(board.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                // Every byte of block n is n's low byte.
                let whole = |got: SequenceStatus| {
                    let n = got.block as u8;
                    assert!(got.status.0.iter().all(|&b| b == n), "{got:?}");
                };
                let mut seen = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if let Some(got) = reader.try_read(1) {
                        whole(got);
                        seen += 1;
                    }
                }
                // At least once, however the threads were scheduled.
                whole(reader.read(1).expect("published"));
                seen + 1
            })
        };
        for n in 1..200_000u64 {
            board.publish(1, &ChannelStatus([n as u8; 24]), false, n);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(watcher.join().unwrap() > 0);
    }
}
