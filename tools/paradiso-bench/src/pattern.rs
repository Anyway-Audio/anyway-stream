// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The test signal, and the check of every frame of it that arrives.
//!
//! Every sample's value is a function of three things only: the stream's
//! seed (a random 64-bit number the sender picks and tells the receiver
//! over the control channel), the channel, and the sample's index on the
//! media clock, which is its RTP timestamp. So the receiver knows what
//! every sample must be without being sent it, and a frame that holds the
//! wrong audio can be told apart: audio of another position (a slip, a
//! repeated packet, packets out of order), audio of another channel, or
//! audio of no position at all (corruption).
//!
//! The function ([`value`]) is the SplitMix64 finaliser applied twice:
//! once to `channel << 32 | index`, then to that XORed with the seed. Its
//! top 17 bits are the sample, a signed value from -65,536 to 65,535 in
//! units of one 24-bit step. That is white noise peaking at about
//! -42 dBFS: quiet, if a person ever routes the stream to a loudspeaker
//! by mistake. All 24 bits of each sample are still checked (the top
//! bits must be the sign's), and a frame of two channels carries 34
//! random bits, so two positions share a frame by chance about once in
//! 2^34. An index is the full 32-bit RTP timestamp, which every receiver
//! counts the same way and which repeats only after 2^32 frames (24.8 h
//! at 48 kHz); a stream here is at most 24 h.
//!
//! An L24 sample crosses `f32` exactly ([`to_f32`], [`from_f32`]), as the
//! library's packetizer and receiver convert with the same scale.

use std::collections::HashMap;

/// The scale between an L24 sample and the library's `f32` audio.
pub const FULL_SCALE: f32 = 8_388_608.0;
/// The bits of randomness in each sample.
pub const SAMPLE_BITS: u32 = 17;
/// Wrong frames looked into beyond the first are only counted: the
/// search is bounded so that a stream of garbage costs little.
pub const CLASSIFY_BUDGET: u64 = 10_000;
/// How many wrong positions, and missing runs, a tally keeps.
pub const KEPT: usize = 4;
/// The furthest a slip is looked for: 20 packets of 1 ms either way.
pub const SLIP_PACKETS: i32 = 20;
const PACKET: i32 = 48;

fn splitmix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The sample due on `channel` at media-clock `index`, in 24-bit steps.
pub fn value(seed: u64, channel: u16, index: u32) -> i32 {
    let word = splitmix(seed ^ splitmix(((channel as u64) << 32) | index as u64));
    (word >> (64 - SAMPLE_BITS)) as i32 - (1 << (SAMPLE_BITS - 1))
}

/// A 24-bit sample as the library's audio.
pub fn to_f32(value: i32) -> f32 {
    value as f32 / FULL_SCALE
}

/// The library's audio back as a 24-bit sample; exact for every value
/// [`to_f32`] gives, and for anything a receiver of L24 produces.
pub fn from_f32(sample: f32) -> i32 {
    (sample * FULL_SCALE).round() as i32
}

/// Fills one packet's interleaved samples, `channels` wide, starting at
/// media-clock `index`.
pub fn fill(seed: u64, channels: u16, index: u32, samples: &mut [f32]) {
    for (frame, chunk) in samples.chunks_exact_mut(channels as usize).enumerate() {
        let at = index.wrapping_add(frame as u32);
        for (channel, sample) in chunk.iter_mut().enumerate() {
            *sample = to_f32(value(seed, channel as u16, at));
        }
    }
}

/// What a wrong frame turned out to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrong {
    /// The audio of the position `offset` frames on (earlier audio for a
    /// negative offset): a slip of a few samples, or with a whole number
    /// of packets, a packet repeated (negative) or out of order (either).
    Slip(i32),
    /// Every channel holds this position's audio, but not all in their
    /// own channel.
    ChannelSwap,
    /// Audio of no position near: corruption.
    Corrupt,
    /// Not looked into: past [`CLASSIFY_BUDGET`].
    Unclassified,
}

/// What a receiver's check has counted, frame by frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tally {
    /// Frames that held exactly the audio due.
    pub correct: u64,
    /// Frames that held audio, but not the audio due.
    pub wrong: u64,
    /// Frames that were silence where audio was due (not received, lost,
    /// or no longer held), counted from the first audio frame on.
    pub missing: u64,
    pub slipped: u64,
    pub swapped: u64,
    pub corrupt: u64,
    pub unclassified: u64,
    /// The most common slip and how many frames had it.
    pub slip_offset: Option<(i32, u64)>,
    /// The first wrong positions: (RTP timestamp, first wrong channel).
    pub wrong_at: Vec<(u32, u16)>,
    /// Runs of missing frames, ended or still open.
    pub missing_runs: u64,
    pub longest_missing: u64,
    /// The first runs: (RTP timestamp of the first missing frame, length).
    pub missing_at: Vec<(u32, u64)>,
    /// The first frame that held audio.
    pub first_audio: Option<u32>,
    /// The run of missing frames under way: its start and length.
    pub open_missing: Option<(u32, u64)>,
    /// One past the last frame checked.
    pub next: Option<u32>,
}

/// Checks frames in order, one at a time.
pub struct Verifier {
    seed: u64,
    channels: u16,
    tally: Tally,
    /// The slip found last, tried first: a slip lasts.
    last_slip: Option<i32>,
    slips: HashMap<i32, u64>,
    expected: Vec<i32>,
    held: Vec<i32>,
}

impl Verifier {
    pub fn new(seed: u64, channels: u16) -> Verifier {
        Verifier {
            seed,
            channels,
            tally: Tally::default(),
            last_slip: None,
            slips: HashMap::new(),
            expected: vec![0; channels as usize],
            held: vec![0; channels as usize],
        }
    }

    pub fn tally(&self) -> &Tally {
        &self.tally
    }

    /// Checks the frame at `index`: `samples` is its audio, interleaved
    /// as read, and `audio` whether the receiver held audio there (false:
    /// it read silence because nothing was received). Frames must come in
    /// order, one after another.
    pub fn frame(&mut self, index: u32, samples: &[f32], audio: bool) {
        self.tally.next = Some(index.wrapping_add(1));
        if !audio {
            if self.tally.first_audio.is_none() {
                return; // before the stream began
            }
            self.tally.missing += 1;
            let run = self.tally.open_missing.get_or_insert((index, 0));
            run.1 += 1;
            return;
        }
        self.tally.first_audio.get_or_insert(index);
        if let Some(run) = self.tally.open_missing.take() {
            self.close_run(run);
        }
        for (channel, sample) in samples.iter().enumerate() {
            self.held[channel] = from_f32(*sample);
            self.expected[channel] = value(self.seed, channel as u16, index);
        }
        if self.held == self.expected {
            self.tally.correct += 1;
            return;
        }
        self.tally.wrong += 1;
        if self.tally.wrong_at.len() < KEPT {
            let channel = (0..self.channels as usize)
                .find(|c| self.held[*c] != self.expected[*c])
                .unwrap_or(0);
            self.tally.wrong_at.push((index, channel as u16));
        }
        match self.classify(index) {
            Wrong::Slip(offset) => {
                self.tally.slipped += 1;
                let count = self.slips.entry(offset).or_insert(0);
                *count += 1;
                let count = *count;
                if self.tally.slip_offset.is_none_or(|(_, most)| count > most) {
                    self.tally.slip_offset = Some((offset, count));
                }
            }
            Wrong::ChannelSwap => self.tally.swapped += 1,
            Wrong::Corrupt => self.tally.corrupt += 1,
            Wrong::Unclassified => self.tally.unclassified += 1,
        }
    }

    fn close_run(&mut self, run: (u32, u64)) {
        self.tally.missing_runs += 1;
        self.tally.longest_missing = self.tally.longest_missing.max(run.1);
        if self.tally.missing_at.len() < KEPT {
            self.tally.missing_at.push(run);
        }
    }

    /// The tally with the open run of missing frames counted as a run.
    pub fn closed_tally(&self) -> Tally {
        let mut tally = self.tally.clone();
        if let Some(run) = tally.open_missing {
            tally.missing_runs += 1;
            tally.longest_missing = tally.longest_missing.max(run.1);
            if tally.missing_at.len() < KEPT {
                tally.missing_at.push(run);
            }
        }
        tally
    }

    /// What the wrong frame at `index`, already read into `held`, holds.
    fn classify(&mut self, index: u32) -> Wrong {
        let looked = self.tally.slipped + self.tally.swapped + self.tally.corrupt;
        if looked >= CLASSIFY_BUDGET {
            return Wrong::Unclassified;
        }
        if self.channels > 1 && self.is_swap(index) {
            return Wrong::ChannelSwap;
        }
        let tried_first = self.last_slip;
        if let Some(offset) = tried_first {
            if self.holds(index, offset) {
                return Wrong::Slip(offset);
            }
        }
        let small = (1..PACKET).flat_map(|d| [-d, d]);
        let packets = (1..=SLIP_PACKETS).flat_map(|k| [-k * PACKET, k * PACKET]);
        for offset in small.chain(packets) {
            if Some(offset) != tried_first && self.holds(index, offset) {
                self.last_slip = Some(offset);
                return Wrong::Slip(offset);
            }
        }
        Wrong::Corrupt
    }

    /// Whether every channel holds the audio due at `index + offset`.
    fn holds(&self, index: u32, offset: i32) -> bool {
        let at = index.wrapping_add(offset as u32);
        (0..self.channels).all(|c| self.held[c as usize] == value(self.seed, c, at))
    }

    /// Whether the channels hold this position's audio exchanged among
    /// themselves: the values held are the values due, as a set, yet not
    /// each in its own channel. One channel differing, even to another
    /// channel's value, is not a swap: the other would be left unmatched.
    fn is_swap(&self, index: u32) -> bool {
        let mut held = self.held.clone();
        let mut due = self.expected.clone();
        debug_assert!(due
            .iter()
            .enumerate()
            .all(|(c, v)| *v == value(self.seed, c as u16, index)));
        held.sort_unstable();
        due.sort_unstable();
        held == due
    }
}

/// What a whole stream came to, once the sender has said which frames it
/// sent: `first` (the RTP timestamp of its first frame) to `end` (one past
/// its last).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Window {
    pub expected: u64,
    pub correct: u64,
    pub wrong: u64,
    /// Every frame in the window that was not audio: before the first
    /// frame received, between, and after the last.
    pub missing: u64,
    /// Of those, before the first frame received...
    pub head_missing: u64,
    /// ...and after the last frame received.
    pub tail_missing: u64,
    /// Frames the check could not place: `expected` less the rest. 0
    /// unless audio came from outside the window (another sender).
    pub unaccounted: i64,
    /// Gaps after the first frame received, the one at the end (cut at
    /// the window's end) included, and the longest.
    pub gaps: u64,
    pub longest_gap: u64,
    /// The first gaps: (RTP timestamp, frames).
    pub gaps_at: Vec<(u32, u64)>,
}

/// Puts the tally into the window the sender reported.
pub fn window(tally: &Tally, first: u32, end: u32) -> Window {
    let expected = end.wrapping_sub(first) as u64;
    let Some(first_audio) = tally.first_audio else {
        return Window {
            expected,
            missing: expected,
            head_missing: expected,
            ..Window::default()
        };
    };
    let head = (first_audio.wrapping_sub(first) as i32).max(0) as u64;
    let next = tally.next.unwrap_or(first_audio);
    // Frames checked past the end were silence; take back those the open
    // run counted. Frames not checked before the end were missed.
    let past_end = next.wrapping_sub(end) as i32;
    let open = tally.open_missing.map_or(0, |(_, length)| length);
    let (taken_back, unread) = match past_end {
        p if p > 0 => ((p as u64).min(open), 0),
        p => (0, (-p) as u64),
    };
    let tail = open - taken_back + unread;
    let missing = head + tally.missing - taken_back + unread;
    let mut gaps_at = tally.missing_at.clone();
    if tail > 0 && gaps_at.len() < KEPT {
        let start = tally.open_missing.map_or(next, |(start, _)| start);
        gaps_at.push((start, tail));
    }
    let window = Window {
        expected,
        correct: tally.correct,
        wrong: tally.wrong,
        missing,
        head_missing: head,
        tail_missing: tail,
        unaccounted: 0,
        gaps: tally.missing_runs + (tail > 0) as u64,
        longest_gap: tally.longest_missing.max(tail),
        gaps_at,
    };
    Window {
        unaccounted: expected as i64 - (window.correct + window.wrong + window.missing) as i64,
        ..window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: u64 = 0x0123_4567_89ab_cdef;
    const START: u32 = u32::MAX - 1000; // crosses the wrap

    /// The frames from `START` for `frames`, as a receiver would read them:
    /// each one's samples (from `source(index)`, the index whose audio it
    /// holds, `None` for silence) on `channels` channels.
    fn feed(
        channels: u16,
        frames: u32,
        source: impl Fn(u32) -> Option<u32>,
        swap: impl Fn(u32) -> bool,
    ) -> Verifier {
        let mut verifier = Verifier::new(SEED, channels);
        let mut samples = vec![0f32; channels as usize];
        for n in 0..frames {
            let index = START.wrapping_add(n);
            let held = source(index);
            for (c, sample) in samples.iter_mut().enumerate() {
                let from = if swap(index) {
                    (channels as usize - 1 - c) as u16
                } else {
                    c as u16
                };
                *sample = held.map_or(0.0, |at| to_f32(value(SEED, from, at)));
            }
            verifier.frame(index, &samples, held.is_some());
        }
        verifier
    }

    #[test]
    fn every_value_crosses_f32_exactly_and_stays_quiet() {
        let mut peak = 0;
        for index in (0..2_000_000u32).chain(u32::MAX - 1000..=u32::MAX) {
            for channel in 0..8 {
                let v = value(SEED, channel, index);
                assert!((-65_536..=65_535).contains(&v), "{v}");
                assert_eq!(from_f32(to_f32(v)), v);
                peak = peak.max(v.abs());
            }
        }
        // It uses its whole range.
        assert!(peak > 65_000, "{peak}");
        // And the edges of the 24-bit range cross too.
        for v in [-8_388_608, -8_388_607, -1, 0, 1, 8_388_607] {
            assert_eq!(from_f32(to_f32(v)), v);
        }
    }

    #[test]
    fn the_signal_depends_on_seed_channel_and_index() {
        let a = value(SEED, 0, 1000);
        assert_ne!(a, value(SEED ^ 1, 0, 1000));
        assert_ne!(a, value(SEED, 1, 1000));
        assert_ne!(a, value(SEED, 0, 1001));
        // Neighbouring frames are unlike each other on every channel.
        let same = (0..10_000u32)
            .filter(|i| (0..2).all(|c| value(SEED, c, *i) == value(SEED, c, i + 1)))
            .count();
        assert_eq!(same, 0);
    }

    #[test]
    fn fill_writes_a_packet_of_the_signal() {
        let mut samples = vec![0f32; 48 * 3];
        fill(SEED, 3, START, &mut samples);
        assert_eq!(from_f32(samples[0]), value(SEED, 0, START));
        assert_eq!(from_f32(samples[5]), value(SEED, 2, START.wrapping_add(1)));
        assert_eq!(
            from_f32(samples[47 * 3 + 1]),
            value(SEED, 1, START.wrapping_add(47))
        );
    }

    #[test]
    fn a_clean_stream_is_all_correct() {
        let verifier = feed(2, 4800, Some, |_| false);
        let tally = verifier.tally();
        assert_eq!(tally.correct, 4800);
        assert_eq!((tally.wrong, tally.missing), (0, 0));
        let w = window(tally, START, START.wrapping_add(4800));
        assert_eq!(w.expected, 4800);
        assert_eq!((w.correct, w.missing, w.unaccounted), (4800, 0, 0));
    }

    #[test]
    fn a_one_sample_slip_is_found_and_named() {
        // From frame 1000 on, each frame holds the audio of the one before.
        let at = START.wrapping_add(1000);
        let verifier = feed(
            2,
            4800,
            |i| {
                Some(if i.wrapping_sub(at) as i32 >= 0 {
                    i.wrapping_sub(1)
                } else {
                    i
                })
            },
            |_| false,
        );
        let tally = verifier.tally();
        assert_eq!(tally.correct, 1000);
        assert_eq!(tally.wrong, 3800);
        assert_eq!(tally.slipped, 3800);
        assert_eq!(tally.slip_offset, Some((-1, 3800)));
        assert_eq!(tally.wrong_at[0], (at, 0));
        assert_eq!((tally.corrupt, tally.swapped, tally.missing), (0, 0, 0));
    }

    #[test]
    fn swapped_channels_are_found_and_named() {
        let verifier = feed(2, 960, Some, |i| i.wrapping_sub(START) >= 480);
        let tally = verifier.tally();
        assert_eq!((tally.correct, tally.wrong, tally.swapped), (480, 480, 480));
        assert_eq!((tally.slipped, tally.corrupt), (0, 0));
    }

    #[test]
    fn a_repeated_packet_is_a_slip_of_one_packet_back() {
        // The packet at frames 480..528 carries the audio of 432..480.
        let verifier = feed(
            2,
            960,
            |i| {
                let n = i.wrapping_sub(START);
                Some(if (480..528).contains(&n) {
                    i.wrapping_sub(48)
                } else {
                    i
                })
            },
            |_| false,
        );
        let tally = verifier.tally();
        assert_eq!((tally.wrong, tally.slipped), (48, 48));
        assert_eq!(tally.slip_offset, Some((-48, 48)));
        assert_eq!(tally.correct, 912);
    }

    #[test]
    fn packets_out_of_order_are_slips_both_ways() {
        // Packets 10 and 11 swapped: one holds audio a packet on, the
        // other a packet back.
        let verifier = feed(
            8,
            960,
            |i| {
                let n = i.wrapping_sub(START);
                Some(match n / 48 {
                    10 => i.wrapping_add(48),
                    11 => i.wrapping_sub(48),
                    _ => i,
                })
            },
            |_| false,
        );
        let tally = verifier.tally();
        assert_eq!((tally.wrong, tally.slipped, tally.corrupt), (96, 96, 0));
        assert_eq!(tally.slip_offset.map(|(_, n)| n), Some(48));
    }

    #[test]
    fn a_lost_packet_is_missing_not_wrong() {
        let verifier = feed(
            2,
            960,
            |i| {
                let n = i.wrapping_sub(START);
                (!(480..528).contains(&n)).then_some(i)
            },
            |_| false,
        );
        let tally = verifier.closed_tally();
        assert_eq!((tally.correct, tally.wrong, tally.missing), (912, 0, 48));
        assert_eq!(tally.missing_runs, 1);
        assert_eq!(tally.longest_missing, 48);
        assert_eq!(tally.missing_at, vec![(START.wrapping_add(480), 48)]);
        let w = window(verifier.tally(), START, START.wrapping_add(960));
        assert_eq!((w.missing, w.head_missing, w.tail_missing), (48, 0, 0));
        assert_eq!(w.unaccounted, 0);
        assert_eq!((w.gaps, w.longest_gap), (1, 48));
        assert_eq!(w.gaps_at, vec![(START.wrapping_add(480), 48)]);
    }

    #[test]
    fn one_channel_taking_anothers_value_is_corruption_not_a_swap() {
        // Frame 50: channel 1 holds channel 0's value, channel 0 its own.
        let mut verifier = Verifier::new(SEED, 2);
        let mut samples = [0f32; 2];
        for n in 0..100u32 {
            let index = START.wrapping_add(n);
            samples[0] = to_f32(value(SEED, 0, index));
            samples[1] = to_f32(value(SEED, if n == 50 { 0 } else { 1 }, index));
            verifier.frame(index, &samples, true);
        }
        let tally = verifier.tally();
        assert_eq!((tally.wrong, tally.swapped, tally.corrupt), (1, 0, 1));
    }

    #[test]
    fn a_flipped_bit_is_corruption() {
        let mut verifier = Verifier::new(SEED, 2);
        let mut samples = [0f32; 2];
        for n in 0..100u32 {
            let index = START.wrapping_add(n);
            samples[0] = to_f32(value(SEED, 0, index));
            samples[1] = to_f32(value(SEED, 1, index) ^ if n == 50 { 1 } else { 0 });
            verifier.frame(index, &samples, true);
        }
        let tally = verifier.tally();
        assert_eq!((tally.correct, tally.wrong, tally.corrupt), (99, 1, 1));
        assert_eq!(tally.wrong_at, vec![(START.wrapping_add(50), 1)]);
    }

    #[test]
    fn silence_before_the_stream_is_not_missing_and_the_window_finds_the_head() {
        // Nothing for 100 frames, then the stream from START + 148: the
        // sender began at START + 100, so its first packet was lost.
        let verifier = feed(
            2,
            1000,
            |i| (i.wrapping_sub(START) >= 148).then_some(i),
            |_| false,
        );
        let tally = verifier.tally();
        assert_eq!(tally.missing, 0);
        assert_eq!(tally.first_audio, Some(START.wrapping_add(148)));
        let w = window(tally, START.wrapping_add(100), START.wrapping_add(1000));
        assert_eq!(w.expected, 900);
        assert_eq!((w.head_missing, w.missing, w.correct), (48, 48, 852));
        assert_eq!(w.unaccounted, 0);
    }

    #[test]
    fn silence_after_the_end_is_not_missing_but_a_lost_last_packet_is() {
        // Audio to START + 952, then silence read on to START + 1100.
        let verifier = feed(
            2,
            1100,
            |i| (i.wrapping_sub(START) < 952).then_some(i),
            |_| false,
        );
        let tally = verifier.tally();
        assert_eq!(tally.missing, 148);
        // The sender sent to START + 1000: its last packet was lost.
        let w = window(tally, START, START.wrapping_add(1000));
        assert_eq!((w.missing, w.tail_missing, w.correct), (48, 48, 952));
        assert_eq!(w.unaccounted, 0);
        assert_eq!((w.gaps, w.longest_gap), (1, 48));
        assert_eq!(w.gaps_at, vec![(START.wrapping_add(952), 48)]);
        // Sent only to START + 952: nothing missing, and the silence after
        // the end is no gap.
        let w = window(tally, START, START.wrapping_add(952));
        assert_eq!((w.missing, w.unaccounted), (0, 0));
        assert_eq!((w.gaps, w.longest_gap), (0, 0));
        assert!(w.gaps_at.is_empty());
        // Checked only to START + 900 of 1000: the rest was not read.
        let short = feed(2, 900, Some, |_| false);
        let w = window(short.tally(), START, START.wrapping_add(1000));
        assert_eq!((w.correct, w.missing, w.tail_missing), (900, 100, 100));
    }

    #[test]
    fn nothing_received_is_all_missing() {
        let verifier = feed(2, 500, |_| None, |_| false);
        let w = window(verifier.tally(), START, START.wrapping_add(480));
        assert_eq!((w.expected, w.missing, w.correct), (480, 480, 0));
    }

    #[test]
    fn classifying_is_bounded() {
        let mut verifier = Verifier::new(SEED, 2);
        let samples = [0.5f32, 0.5];
        for n in 0..(CLASSIFY_BUDGET as u32 + 10) {
            verifier.frame(n, &samples, true);
        }
        let tally = verifier.tally();
        assert_eq!(tally.corrupt, CLASSIFY_BUDGET);
        assert_eq!(tally.unclassified, 10);
        assert_eq!(tally.wrong_at.len(), KEPT);
    }
}
