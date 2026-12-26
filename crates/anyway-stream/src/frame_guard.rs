// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Tells a stream sent in another format than described: its payloads,
//! read as described, hold other numbers of frames than its RTP timestamps
//! move by.
//!
//! A receiver knows a packet's format only from the stream's description.
//! When a sender changes its channels, encoding or packet time before the
//! new description is here, a payload that still divides into whole frames
//! would be decoded as noise. RTP's timestamp moves by the frames sent (RFC
//! 3550 section 5.1), so each packet tells, by the next one's timestamp,
//! how many frames it really held.
//!
//! One step that does not match proves nothing: a sender that restarts, or
//! whose clock steps, makes one too. So the format is taken for another
//! when three packets that follow each other, in number and in arrival,
//! give two steps that both do not match, and both make the payload whole
//! frames of one same other size. It is taken for the described one again
//! at the first two packets whose timestamps and frames agree.
//!
//! Not told: another format whose frames are as long in bytes as the
//! described one's (4 channels of L24 and 6 of L16), and another sampling
//! rate, whose timestamps move by its own frames.

/// A packet as the guard sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Heard {
    pub(crate) sequence: u16,
    pub(crate) timestamp: u32,
    /// The frames its payload holds, read as described.
    pub(crate) frames: u32,
    /// The payload's bytes.
    pub(crate) bytes: u32,
}

/// What the guard says of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Nothing says it is not in the format described.
    Fits,
    /// In another format, and so were the two before it, which were let
    /// through. The frames each really holds.
    Found([Heard; 2], u32),
    /// In another format, as those before it. The frames it really holds,
    /// as far as known.
    Wrong(u32),
}

/// See the module's text. Fixed in size; a packet in order costs a few
/// comparisons.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FrameGuard {
    last: Option<Heard>,
    /// The packet before `last`, and the bits of a frame their step gave,
    /// when it did not match.
    suspect: Option<(Heard, u32)>,
    /// The stream is in another format; the frames of its packets.
    wrong: Option<u32>,
    /// The latest step from one packet to the next was as described.
    fitted: bool,
}

impl FrameGuard {
    pub(crate) fn forget(&mut self) {
        *self = FrameGuard::default();
    }

    pub(crate) fn take(&mut self, now: Heard) -> Verdict {
        let Some(last) = self.last else {
            self.last = Some(now);
            return self.as_before();
        };
        let packets = now.sequence.wrapping_sub(last.sequence) as i16;
        if packets == 0 {
            return self.as_before(); // A copy.
        }
        self.last = Some(now);
        let suspect = self.suspect.take();
        let moved = now.timestamp.wrapping_sub(last.timestamp) as i32;
        let fits = if packets == 1 {
            i64::from(moved) == i64::from(last.frames)
        } else {
            // Over a gap or out of order, when both are of one size.
            last.frames == now.frames
                && i64::from(moved) == i64::from(packets) * i64::from(last.frames)
        };
        if fits {
            self.wrong = None;
            self.fitted = true;
            return Verdict::Fits;
        }
        if packets != 1 {
            return self.as_before();
        }
        self.fitted = false;
        let Some(bits) = frame_bits(last.bytes, moved) else {
            return self.as_before();
        };
        let step = moved as u32;
        if self.wrong.is_some() {
            self.wrong = Some(step);
            return Verdict::Wrong(step);
        }
        match suspect {
            Some((before, same)) if same == bits => {
                self.wrong = Some(step);
                Verdict::Found([before, last], step)
            }
            _ => {
                self.suspect = Some((last, bits));
                Verdict::Fits
            }
        }
    }

    /// The frames `now` really holds, as far as known: those read as
    /// described, unless the stream is found to be in another format.
    pub(crate) fn sent_frames(&mut self, now: Heard) -> u32 {
        match self.take(now) {
            Verdict::Fits => now.frames,
            Verdict::Found(_, sent) | Verdict::Wrong(sent) => sent,
        }
    }

    /// Whether the stream is found to be in another format than described.
    pub(crate) fn is_wrong(&self) -> bool {
        self.wrong.is_some()
    }

    /// Whether the latest packets say that it is in the format described.
    pub(crate) fn is_right(&self) -> bool {
        self.fitted
    }

    fn as_before(&self) -> Verdict {
        self.wrong.map_or(Verdict::Fits, Verdict::Wrong)
    }
}

/// The bits of one frame, if a payload of `bytes` bytes is `frames` frames
/// of samples of 16, 20, 24 or 32 bits. (20-bit samples may leave the last
/// half byte unused: RFC 3190 clause 4.)
fn frame_bits(bytes: u32, frames: i32) -> Option<u32> {
    let frames = u32::try_from(frames).ok().filter(|&f| f > 0)?;
    let bits = bytes.checked_mul(8)?;
    if bits % frames == 0 {
        let frame = bits / frames;
        if frame > 0 && [16, 20, 24].iter().any(|width| frame % width == 0) {
            return Some(frame);
        }
    }
    let odd = bits.checked_sub(4)?;
    (odd > 0 && odd % frames == 0 && (odd / frames) % 20 == 0).then(|| odd / frames)
}

#[cfg(test)]
mod tests {
    use crate::merge::{Disagreement, MergeConfig, Merger, Offer, ReceiverClass};
    use crate::receiver::{Receiver, ReceiverConfig};
    use crate::sender::Packetizer;
    use anyway_stream_proto::pcm::Encoding;

    const PT: u8 = 97;
    const MS: i64 = 1_000_000;
    const ENCODINGS: [Encoding; 5] = [
        Encoding::L16,
        Encoding::L20,
        Encoding::L24,
        Encoding::F32,
        Encoding::Am824,
    ];

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            (self.next() >> 11) % n
        }
        fn percent(&mut self, p: u64) -> bool {
            self.below(100) < p
        }
        fn one_of<T: Copy>(&mut self, of: &[T]) -> T {
            of[self.below(of.len() as u64) as usize]
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct Format {
        encoding: Encoding,
        channels: usize,
    }

    impl Format {
        fn any(rng: &mut Rng) -> Format {
            let encoding = rng.one_of(&ENCODINGS);
            let channels = 1 + rng.below(8) as usize;
            let channels = match encoding {
                Encoding::Am824 => channels.next_multiple_of(2),
                _ => channels,
            };
            Format { encoding, channels }
        }

        fn receiver(self) -> Receiver {
            Receiver::new(ReceiverConfig::new(
                PT,
                self.encoding,
                self.channels,
                48_000,
                4096,
            ))
        }

        /// A packet of `frames` frames, every sample 0.5.
        fn packet(self, ssrc: u32, sequence: u16, timestamp: u32, frames: usize) -> Vec<u8> {
            let mut out = Vec::new();
            Packetizer::new(PT, self.encoding, self.channels, ssrc, sequence).packet(
                timestamp,
                &vec![0.5; frames * self.channels],
                &mut out,
            );
            out
        }

        fn frames_in(self, packet: &[u8]) -> Option<usize> {
            self.encoding
                .whole_frames(packet.len() - 12, self.channels)
                .filter(|&f| f > 0)
        }

        /// The least and the greatest sample the ring gives.
        fn heard(self, r: &Receiver, timestamp: u32, frames: usize) -> (f32, f32) {
            let mut out = vec![9.0; frames * self.channels];
            r.reader().read(timestamp, &mut out);
            out.iter()
                .fold((f32::MAX, f32::MIN), |(a, b), &x| (a.min(x), b.max(x)))
        }
    }

    fn merger(format: Format, frames: usize) -> Merger {
        Merger::new(MergeConfig {
            legs: 2,
            class: ReceiverClass::A,
            hbr: false,
            sample_rate: 48_000,
            payload_type: PT,
            encoding: format.encoding,
            channels: format.channels,
            packet_frames: frames as u32,
            ring_frames: 4096,
            on_disagreement: Disagreement::default(),
        })
    }

    /// The sender goes from 2 channels to 4 and back, the description
    /// staying at 2: silence from the change on, once three packets of the
    /// new format are here, the first two put to silence too; counted; and
    /// audio again at the second packet that fits.
    #[test]
    fn a_stream_that_changes_its_channels_is_silence_until_it_fits_again() {
        let two = Format {
            encoding: Encoding::L24,
            channels: 2,
        };
        let four = Format { channels: 4, ..two };
        let mut r = two.receiver();
        let mut sent = 0u32;
        // Across a wrap of both numbers.
        let at = |n: u32| (65_530u16.wrapping_add(n as u16), (n * 48).wrapping_sub(500));
        let mut send = |r: &mut Receiver, format: Format| {
            let (sequence, timestamp) = at(sent);
            let packet = format.packet(1, sequence, timestamp, 48);
            r.push(&packet, i64::from(sent) * MS, None).unwrap();
            sent += 1;
            timestamp
        };
        for _ in 0..10 {
            send(&mut r, two);
        }
        assert_eq!(r.counts().misframed, 0);
        let first = send(&mut r, four);
        send(&mut r, four);
        assert_eq!(r.counts().misframed, 0, "two could be a restart");
        send(&mut r, four);
        assert_eq!(r.counts().misframed, 3);
        assert_eq!(two.heard(&r, first, 6 * 48), (0.0, 0.0));
        assert_eq!(two.heard(&r, first.wrapping_sub(48), 48), (0.5, 0.5));
        for _ in 0..100 {
            send(&mut r, four);
        }
        assert_eq!(r.counts().misframed, 103);
        assert_eq!(two.heard(&r, first, 103 * 48), (0.0, 0.0));
        let back = send(&mut r, two);
        assert_eq!(two.heard(&r, back, 48), (0.0, 0.0));
        let second = send(&mut r, two);
        assert_eq!(two.heard(&r, second, 48), (0.5, 0.5));
        let counts = r.counts();
        assert_eq!((counts.misframed, counts.lost), (104, 0));
        assert_eq!(counts.restarts(), 1, "not one for each packet: {counts:?}");
        assert_eq!(r.counts_reader().read(), counts);
    }

    /// Any format described and any other sent whose packets pass for it:
    /// found at the third packet, none of it in the ring; the described
    /// one plays again at its second packet. Loss is still counted.
    #[test]
    fn every_other_format_is_found_at_the_third_packet() {
        let mut rng = Rng(0x5eed_1234_9876_0001);
        let mut tried = 0;
        while tried < 3_000 {
            let (described, sent) = (Format::any(&mut rng), Format::any(&mut rng));
            let frames = rng.one_of(&[6usize, 12, 16, 48, 96, 192]);
            let right = rng.one_of(&[6usize, 12, 16, 48, 96, 192]);
            let probe = sent.packet(1, 0, 0, frames);
            match described.frames_in(&probe) {
                Some(read) if read != frames && read <= 4096 => {}
                _ => continue,
            }
            tried += 1;
            let mut r = described.receiver();
            let (mut sequence, mut timestamp) = (rng.next() as u16, rng.next() as u32);
            let mut now = 0;
            let mut push = |r: &mut Receiver, format: Format, frames: usize, skip: u16| {
                sequence = sequence.wrapping_add(skip);
                timestamp = timestamp.wrapping_add(u32::from(skip) * frames as u32);
                now += MS;
                let at = timestamp;
                let packet = format.packet(1, sequence, timestamp, frames);
                assert_eq!(r.push(&packet, now, None).unwrap(), Some(at));
                sequence = sequence.wrapping_add(1);
                timestamp = timestamp.wrapping_add(frames as u32);
                at
            };
            // Also when it begins in the other format.
            for _ in 0..rng.below(4) {
                push(&mut r, described, right, 0);
            }
            let what = format!("{described:?} described, {sent:?} of {frames}");
            assert_eq!(r.counts().misframed, 0, "{what}");
            let first = push(&mut r, sent, frames, 0);
            push(&mut r, sent, frames, 0);
            push(&mut r, sent, frames, 0);
            assert_eq!(r.counts().misframed, 3, "{what}");
            push(&mut r, sent, frames, 2);
            push(&mut r, sent, frames, 0);
            let counts = r.counts();
            assert_eq!(
                (counts.misframed, counts.lost),
                (5, 2),
                "{what}: {counts:?}"
            );
            assert_eq!(described.heard(&r, first, 7 * frames), (0.0, 0.0), "{what}");
            push(&mut r, described, right, 0);
            let plays = push(&mut r, described, right, 0);
            assert_eq!(r.counts().misframed, 6, "{what}");
            if described.encoding != Encoding::Am824 {
                assert_eq!(described.heard(&r, plays, right), (0.5, 0.5), "{what}");
            }
        }
    }

    struct Sent {
        ssrc: u32,
        sequence: u16,
        timestamp: u32,
        frames: usize,
        at: i64,
    }

    /// A right stream with every trouble a sender may make: its packet time
    /// changes, packets are short, it stops for long, and it restarts or
    /// its clock steps, never at two packets in a row.
    fn right_stream(rng: &mut Rng, count: usize) -> Vec<Sent> {
        let sizes = [6usize, 12, 16, 48, 96, 192];
        let (mut ssrc, mut frames) = (1, rng.one_of(&sizes));
        // Near a wrap of each.
        let mut sequence = (rng.below(200) as u16).wrapping_sub(100);
        let mut timestamp = (rng.below(20_000) as u32).wrapping_sub(10_000);
        let (mut at, mut calm) = (0, 0);
        let mut out = Vec::new();
        for _ in 0..count {
            calm += 1;
            if calm > 2 && rng.percent(5) {
                calm = 0;
                match rng.below(6) {
                    0 => timestamp = rng.next() as u32,
                    // Such steps as another format would make.
                    1 | 2 => {
                        let step = (frames as u32).wrapping_mul(1 + rng.below(8) as u32);
                        timestamp = timestamp.wrapping_add(step / 2);
                    }
                    3 => timestamp = timestamp.wrapping_sub(rng.below(3 * frames as u64) as u32),
                    4 => {
                        sequence = rng.next() as u16;
                        timestamp = rng.next() as u32;
                    }
                    _ => ssrc += 1,
                }
            }
            if rng.percent(2) {
                frames = rng.one_of(&sizes);
            }
            if rng.percent(1) {
                at += 6_000 * MS;
            }
            let now = if rng.percent(3) {
                1 + rng.below(frames as u64) as usize
            } else {
                frames
            };
            out.push(Sent {
                ssrc,
                sequence,
                timestamp,
                frames: now,
                at,
            });
            sequence = sequence.wrapping_add(1);
            timestamp = timestamp.wrapping_add(now as u32);
            at += MS;
        }
        out
    }

    /// What of `sent` arrives, and when: lost alone and in runs, doubled,
    /// and out of order.
    fn network(rng: &mut Rng, sent: &[Sent]) -> Vec<(i64, usize)> {
        let (loss, double, late) = (rng.below(30), rng.below(20), rng.below(40));
        let mut out = Vec::new();
        let mut gone = 0;
        for (n, packet) in sent.iter().enumerate() {
            if gone == 0 && rng.percent(1) {
                gone = rng.below(40);
            }
            gone = gone.saturating_sub(1);
            if gone > 0 || rng.percent(loss) {
                continue;
            }
            for _ in 0..1 + u32::from(rng.percent(double)) {
                let delay = if rng.percent(late) { rng.below(5) } else { 0 };
                let jitter = rng.below(500_000) as i64;
                out.push((packet.at + delay as i64 * MS + jitter, n));
            }
        }
        out.sort();
        out
    }

    /// The guard never silences a right stream: whatever its sender and the
    /// network do to it, on one path or two, no packet is counted, and each
    /// one stored is heard as sent.
    #[test]
    fn a_right_stream_is_never_silenced() {
        let rounds: u64 = std::env::var("FRAME_GUARD_ROUNDS").map_or(400, |n| n.parse().unwrap());
        let (mut stored, mut jumps) = (0u64, 0);
        for seed in crate::seeds::seeds(1, rounds) {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let format = Format::any(&mut rng);
            let sent = right_stream(&mut rng, 400);
            let mut r = format.receiver();
            let mut merger = rng.percent(50).then(|| merger(format, sent[0].frames));
            let mut arrivals: Vec<(i64, usize, usize)> = Vec::new();
            for leg in 0..1 + usize::from(merger.is_some()) {
                let came = network(&mut rng, &sent);
                arrivals.extend(came.into_iter().map(|(at, n)| (at, leg, n)));
            }
            arrivals.sort();
            for (at, leg, n) in arrivals {
                let s = &sent[n];
                let packet = format.packet(s.ssrc, s.sequence, s.timestamp, s.frames);
                if let Some(merger) = &mut merger {
                    if !matches!(merger.offer(leg, &packet, at), Offer::First | Offer::Pass) {
                        continue;
                    }
                }
                let taken = r.push(&packet, at, None).unwrap();
                assert_eq!(
                    r.counts().misframed,
                    0,
                    "seed {seed}, packet {n}, {format:?}"
                );
                if taken.is_some() && format.encoding != Encoding::Am824 {
                    let heard = format.heard(&r, s.timestamp, s.frames);
                    assert_eq!(heard, (0.5, 0.5), "seed {seed}, packet {n}");
                    stored += 1;
                }
            }
            jumps += r.counts().restarts();
        }
        assert!(stored > 10_000 && jumps > 100, "{stored} {jumps}");
    }

    /// Two paths, and a change on both and back: found and ended as on one,
    /// with every packet handed on.
    #[test]
    fn a_change_of_format_on_two_paths_is_found() {
        let two = Format {
            encoding: Encoding::L24,
            channels: 2,
        };
        for channels in [1, 4, 8] {
            let mut r = two.receiver();
            let mut merger = merger(two, 48);
            let mut after = 0;
            for n in 0..300u32 {
                let changed = n / 100 == 1;
                let format = if changed {
                    Format { channels, ..two }
                } else {
                    two
                };
                let packet = format.packet(1, n as u16, n * 48, 48);
                if n == 160 {
                    assert_eq!(two.heard(&r, 100 * 48, 60 * 48), (0.0, 0.0));
                }
                for leg in 0..2 {
                    let at = i64::from(n) * MS + leg as i64 * 300_000;
                    let offer = merger.offer(leg, &packet, at);
                    if matches!(offer, Offer::First | Offer::Pass) {
                        r.push(&packet, at, None).unwrap();
                        after += u64::from(changed);
                    }
                }
            }
            let counts = r.counts();
            assert_eq!((after, counts.misframed), (100, 101), "{counts:?}");
            assert_eq!(two.heard(&r, 230 * 48, 40 * 48), (0.5, 0.5));
        }
    }

    /// What the guard says it can't tell, so that the text stays true.
    #[test]
    fn a_format_with_frames_as_long_is_not_told() {
        let described = Format {
            encoding: Encoding::L24,
            channels: 4,
        };
        let sent = Format {
            encoding: Encoding::L16,
            channels: 6,
        };
        let mut r = described.receiver();
        for n in 0..50u32 {
            let packet = sent.packet(1, n as u16, n * 48, 48);
            r.push(&packet, i64::from(n) * MS, None).unwrap();
        }
        assert_eq!(r.counts().misframed, 0);
    }

    /// Finding another format, silencing it and coming back allocate
    /// nothing.
    #[test]
    fn a_change_of_format_allocates_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        let two = Format {
            encoding: Encoding::L24,
            channels: 2,
        };
        for channels in [1, 4] {
            let four = Format { channels, ..two };
            let packets: Vec<Vec<u8>> = (0..300u32)
                .map(|n| {
                    let format = if n / 100 == 1 { four } else { two };
                    format.packet(1, n as u16, n * 48, 48)
                })
                .collect();
            let mut r = two.receiver();
            // As long as the longest was decoded before.
            r.push(&two.packet(1, 65_534, 0u32.wrapping_sub(192), 96), 0, None)
                .unwrap();
            let before = EVENTS.with(Cell::get);
            COUNTING.with(|c| c.set(true));
            for (n, packet) in packets.iter().enumerate() {
                r.push(packet, n as i64 * MS, None).unwrap();
            }
            COUNTING.with(|c| c.set(false));
            assert_eq!(EVENTS.with(Cell::get) - before, 0);
            assert_eq!(r.counts().misframed, 101);
        }
    }

    /// How many packets of another format come before it is found, with
    /// loss: `cargo test --release -- --ignored --nocapture how_soon`.
    #[test]
    #[ignore = "a measurement: prints its figures"]
    fn how_soon_another_format_is_found() {
        let two = Format {
            encoding: Encoding::L24,
            channels: 2,
        };
        let four = Format { channels: 4, ..two };
        let mut rng = Rng(77);
        for loss in [0, 1, 5, 10, 20, 50] {
            let mut took: Vec<u32> = Vec::new();
            for _ in 0..5_000 {
                let mut r = two.receiver();
                for n in 0.. {
                    if rng.percent(loss) {
                        continue;
                    }
                    let packet = four.packet(1, n as u16, n * 48, 48);
                    r.push(&packet, i64::from(n) * MS, None).unwrap();
                    if r.counts().misframed > 0 {
                        took.push(n + 1);
                        break;
                    }
                }
            }
            took.sort_unstable();
            let at = |p: usize| took[(took.len() - 1) * p / 1000];
            println!(
                "{loss} % lost: found with packet {} (median), {} (99 %), {} (most)",
                at(500),
                at(990),
                at(1000)
            );
        }
    }
}

/// The rules by themselves, packet by packet.
#[cfg(test)]
mod rules {
    use super::*;

    /// A packet of 48 frames read as described, 288 bytes, at `sequence`,
    /// stamped `timestamp`.
    fn at(sequence: u16, timestamp: u32) -> Heard {
        Heard {
            sequence,
            timestamp,
            frames: 48,
            bytes: 288,
        }
    }

    /// Against the definition: a frame of `bits` bits, a whole number of 16,
    /// 20 or 24 bit samples (32 is two of 16), `frames` of which fill the
    /// payload, or all but its last half byte where samples have 20 bits.
    #[test]
    fn the_bits_of_a_frame_are_those_that_fill_the_payload() {
        for bytes in 0..400u32 {
            for frames in -2..200i32 {
                let fills =
                    |bits: u32, of: u32| i64::from(bits) * i64::from(frames) == i64::from(of);
                let whole = (1..=bytes * 8)
                    .find(|&b| fills(b, bytes * 8) && [16, 20, 24].iter().any(|w| b % w == 0));
                let half = (20..=bytes * 8)
                    .step_by(20)
                    .find(|&b| fills(b, bytes * 8 - 4));
                assert_eq!(
                    frame_bits(bytes, frames),
                    whole.or(half),
                    "{bytes} {frames}"
                );
            }
        }
        assert_eq!(frame_bits(u32::MAX, 48), None);
    }

    /// A guard that found another format: packets of 24 frames that read as
    /// 48.
    fn found() -> FrameGuard {
        let mut guard = FrameGuard::default();
        assert_eq!(guard.take(at(0, 0)), Verdict::Fits);
        assert_eq!(guard.take(at(1, 24)), Verdict::Fits);
        let before = [at(0, 0), at(1, 24)];
        assert_eq!(guard.take(at(2, 48)), Verdict::Found(before, 24));
        guard
    }

    #[test]
    fn what_was_found_stays_until_a_step_fits_or_it_is_forgotten() {
        // A copy, a gap that does not fit and one between two sizes: as it was.
        for next in [
            at(2, 48),
            at(5, 48 + 3 * 24),
            Heard {
                frames: 24,
                ..at(5, 48 + 3 * 48)
            },
        ] {
            assert_eq!(found().take(next), Verdict::Wrong(24), "{next:?}");
        }
        // The described step, also over a gap and backwards: over.
        for next in [at(3, 96), at(5, 48 + 3 * 48), at(1, 0)] {
            let mut guard = found();
            assert_eq!(guard.take(next), Verdict::Fits, "{next:?}");
            assert_eq!(guard.sent_frames(next), 48);
        }
        let mut guard = found();
        assert_eq!(guard.sent_frames(at(3, 72)), 24);
        guard.forget();
        assert_eq!(guard.take(at(4, 96)), Verdict::Fits);
        assert_eq!(guard.take(at(5, 144)), Verdict::Fits);
    }

    #[test]
    fn two_steps_of_different_formats_are_not_one() {
        let mut guard = FrameGuard::default();
        guard.take(at(0, 0));
        // 24 frames of 96 bits, then 12 of 192: a stray each.
        assert_eq!(guard.take(at(1, 24)), Verdict::Fits);
        assert_eq!(guard.take(at(2, 36)), Verdict::Fits);
        let before = [at(1, 24), at(2, 36)];
        assert_eq!(guard.take(at(3, 48)), Verdict::Found(before, 12));
    }
}
