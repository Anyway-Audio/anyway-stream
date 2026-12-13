// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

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

use paradiso_proto::pcm::{self, Encoding};
use paradiso_proto::rtp::{RtpError, RtpPacket};

use crate::ring::{self, RingReader, RingWriter};

/// Consecutive packets too old to store before the stream is taken to have
/// restarted with new timestamps.
const RESTART_AFTER: u32 = 50;

#[derive(Debug, Clone, Copy)]
pub struct ReceiverConfig {
    pub payload_type: u8,
    pub encoding: Encoding,
    pub channels: usize,
    pub sample_rate: u32,
    /// Ring size in frames; rounded up to a power of two. It bounds the link
    /// offset: audio older than this is overwritten.
    pub capacity_frames: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReceiverStats {
    pub packets: u64,
    /// Sequence numbers that never arrived (reduced when one turns up late).
    pub lost: u64,
    /// Packets that arrived after a later one.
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

pub struct Receiver {
    config: ReceiverConfig,
    ring: RingWriter,
    /// The sender being played, and how many packets in a row came from
    /// someone else.
    sender: Option<u32>,
    foreign_run: u32,
    next_sequence: Option<u16>,
    stale_run: u32,
    last_arrival: Option<(i64, u32)>,
    stats: ReceiverStats,
    scratch: Vec<f32>,
}

impl Receiver {
    pub fn new(config: ReceiverConfig) -> Self {
        let (ring, _) = ring::ring(config.channels, config.capacity_frames);
        Receiver {
            config,
            ring,
            sender: None,
            foreign_run: 0,
            next_sequence: None,
            stale_run: 0,
            last_arrival: None,
            stats: ReceiverStats::default(),
            scratch: Vec::new(),
        }
    }

    pub fn capacity_frames(&self) -> usize {
        self.ring.capacity_frames()
    }

    /// A reader of this stream's audio, for this or any other thread.
    /// Frames that have not arrived, or that are older than the ring
    /// holds, read as silence. Each reader counts its own underruns.
    pub fn reader(&self) -> RingReader {
        self.ring.reader()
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
        let packet = RtpPacket::parse(packet)?;
        let frame_bytes = self.config.encoding.bytes_per_sample() * self.config.channels;
        let frames = packet.payload.len() / frame_bytes;
        if packet.header.payload_type != self.config.payload_type
            || frames == 0
            || packet.payload.len() % frame_bytes != 0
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
                if self.foreign_run < RESTART_AFTER {
                    return Ok(None);
                }
                self.reset();
            }
            _ => {}
        }
        self.sender = Some(packet.header.ssrc);
        self.foreign_run = 0;
        self.stats.packets += 1;
        let timestamp = packet.header.timestamp;

        // Sequence accounting.
        match self.next_sequence {
            None => self.next_sequence = Some(packet.header.sequence.wrapping_add(1)),
            Some(expected) => {
                let ahead = packet.header.sequence.wrapping_sub(expected) as i16;
                if ahead >= 0 {
                    self.stats.lost += ahead as u64;
                    self.next_sequence = Some(packet.header.sequence.wrapping_add(1));
                } else {
                    self.stats.reordered += 1;
                    self.stats.lost = self.stats.lost.saturating_sub(1);
                }
            }
        }

        // Arrival statistics.
        if let Some((last_ns, last_timestamp)) = self.last_arrival {
            let sent_apart = timestamp.wrapping_sub(last_timestamp) as i32 as f64 * 1e9
                / self.config.sample_rate as f64;
            let deviation = ((arrival_local_ns - last_ns) as f64 - sent_apart).abs();
            self.stats.jitter_ns += (deviation - self.stats.jitter_ns) / 16.0;
        }
        self.last_arrival = Some((arrival_local_ns, timestamp));
        if let Some(now) = arrival_timestamp {
            let transit = now.wrapping_sub(timestamp) as i32;
            self.stats.transit_frames = Some(match self.stats.transit_frames {
                Some((low, high)) => (low.min(transit), high.max(transit)),
                None => (transit, transit),
            });
        }

        // Placement. A packet behind the newest lands in its own slot if
        // the ring still covers it.
        if let Some(head) = self.ring.head() {
            let behind = head.wrapping_sub(timestamp) as i32;
            if behind > 0 && behind as usize > self.capacity_frames() {
                self.stats.too_late += 1;
                self.stale_run += 1;
                if self.stale_run >= RESTART_AFTER {
                    self.reset();
                }
                return Ok(None);
            }
        }
        self.stale_run = 0;

        self.scratch.resize(frames * self.config.channels, 0.0);
        pcm::decode_f32(self.config.encoding, packet.payload, &mut self.scratch);
        self.ring.put(timestamp, &self.scratch);
        Ok(Some(timestamp))
    }

    /// Forgets the stream position, for a sender that restarted.
    pub fn reset(&mut self) {
        self.ring.reset();
        self.next_sequence = None;
        self.stale_run = 0;
        self.last_arrival = None;
    }

    /// One past the newest timestamp received.
    pub fn head(&self) -> Option<u32> {
        self.ring.head()
    }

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
}
