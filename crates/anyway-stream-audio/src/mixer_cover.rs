// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A feed that takes an output from another: what plays goes on until the new
//! one is really there, however long, and nothing breaks at the change. Child
//! of `mixer_start.rs`, for its simulated card and senders.
use super::*;

use anyway_stream::proto::pcm::Encoding;
use anyway_stream::receiver::{self, ReceiverConfig};
use anyway_stream::sender::Packetizer;

/// How many random worlds a case is tried in: fewer where the code is not
/// optimised, and takes twenty times as long.
const WORLDS: u64 = if cfg!(debug_assertions) { 1 } else { 12 };

/// `A` plays at 0.5, and `B` (0.25) was received for 1.5 s and more.
fn a_plays(block: usize, packets: bool, seed: u64) -> (Sim, RingReader) {
    let mut sim = Sim::new(48_000, block, Card::Quiet, false, seed);
    let a = sim.sender(1, ChannelSet::ALL, 0.5, false);
    let b = sim.sender(1, ChannelSet::ALL, 0.25, packets);
    sim.run_ms(500);
    let feed = sim.feed(&a, 0, 0);
    sim.add(1, feed);
    sim.run_ms(1_500 + seed as usize * 7 % 40);
    (sim, b)
}

/// ms of silence, in samples of streams that are never below 0.25.
fn silent_ms(sim: &Sim, from: usize) -> f64 {
    sim.ms(sim.out[from..].iter().filter(|s| **s < 0.249).count())
}

/// Added while the packets of its stream are missing, a feed leaves the output
/// to the one before it until its stream is back, after 30 ms or 5 s. And in
/// the same run: a whole stream sounds in the next block, so that this is not
/// had by waiting.
#[test]
fn a_feed_added_in_a_gap_waits_until_its_stream_is_there() {
    let mut worst = 0.0f64;
    for packets in [false, true] {
        for block in [128usize, 480, 32, 1_024] {
            if cfg!(debug_assertions) && ![128, 480].contains(&block) {
                continue;
            }
            let (mut sim, b) = a_plays(block, packets, 1);
            let from = sim.out.len();
            let feed = sim.feed(&b, 1, 0);
            sim.add(2, feed);
            sim.run_ms(300);
            assert!(
                sim.out[from] < 0.5,
                "packets {packets} {block}: not at once"
            );
            assert_eq!(silent_ms(&sim, from), 0.0);
            assert!((sim.out.last().unwrap() - 0.25).abs() < 1e-5);

            for gap in [30i64, 80, 180, 1_000, 5_000] {
                for seed in 0..WORLDS {
                    let (mut sim, b) = a_plays(block, packets, seed);
                    sim.senders[1].next += gap * 48;
                    // From when the gap can be seen: a block and some packets.
                    let seen = 8 + block * 2 / 48;
                    let into = seen + sim.random.next((gap - 25).max(1)) as usize;
                    sim.run_ms(into);
                    let feed = sim.feed(&b, 1, 0);
                    let stats = sim.add(2, feed);
                    let from = sim.out.len();
                    sim.run_ms(gap as usize + 500);
                    let silent = silent_ms(&sim, from);
                    worst = worst.max(silent);
                    assert_eq!(
                        silent, 0.0,
                        "packets {packets}, blocks of {block}, gap {gap}, added {into} ms into it"
                    );
                    assert_eq!(stats.start(), FeedStart::Began);
                    assert!((sim.out.last().unwrap() - 0.25).abs() < 1e-5);
                }
            }
        }
    }
    println!("measured: worst silence {worst} ms");
}

/// A stream that has stopped for good never takes an output from one that
/// plays; alone on its output its feed begins after 200 ms, for whoever waits
/// for it, and is heard as soon as its stream is.
#[test]
fn a_stopped_stream_takes_nothing_and_alone_it_begins() {
    for packets in [false, true] {
        let (mut sim, b) = a_plays(480, packets, 2);
        sim.senders[1].next += 3_600 * 48_000;
        sim.run_ms(100);
        let feed = sim.feed(&b, 1, 0);
        let stats = sim.add(2, feed);
        let from = sim.out.len();
        sim.run_ms(5_000);
        assert_eq!(stats.start(), FeedStart::Waiting);
        assert!(sim.out[from..].iter().all(|s| (s - 0.5).abs() < 1e-5));
        // What it waited for goes: now nobody has the output but it.
        sim.commands
            .try_send(MixerCommand::Remove(FeedId(1)))
            .unwrap();
        sim.run_ms(50);
        assert_eq!(stats.start(), FeedStart::Began);

        let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 2);
        let b = sim.sender(1, ChannelSet::ALL, 0.25, packets);
        sim.run_ms(1_500);
        sim.senders[0].next += 1_000 * 48;
        sim.run_ms(100);
        let feed = sim.feed(&b, 0, 0);
        let stats = sim.add(2, feed);
        sim.run_ms(180);
        assert_eq!(stats.start(), FeedStart::Waiting);
        sim.run_ms(40);
        assert_eq!(stats.start(), FeedStart::Began);
        sim.run_ms(1_500);
        assert!((sim.out.last().unwrap() - 0.25).abs() < 1e-5);
    }
}

/// A stream that loses packets all the time still takes the output, though it
/// is never whole; and not over a hole.
#[test]
fn a_stream_with_steady_loss_still_takes_its_output() {
    for packets in [false, true] {
        for block in [128usize, 480, 1_024] {
            for loss in [2i64, 10, 30] {
                let mut most = 0;
                for seed in 0..WORLDS {
                    for alone in [false, true] {
                        let (mut sim, b) = a_plays(block, packets, seed);
                        if alone {
                            sim.commands
                                .try_send(MixerCommand::Remove(FeedId(1)))
                                .unwrap();
                        }
                        sim.senders[1].loss = loss;
                        sim.run_ms(500);
                        let feed = sim.feed(&b, 1, 0);
                        let stats = sim.add(2, feed);
                        let mut waited = 0;
                        while stats.start() != FeedStart::Began {
                            sim.run(1);
                            waited += block;
                            assert!(waited < 10 * 48_000, "{packets} {block} {loss} %: never");
                        }
                        most = most.max(waited / 48);
                        assert!(!alone || waited / 48 <= 250, "alone: {waited}");
                    }
                }
                println!("packets {packets}, blocks of {block}, {loss} % lost: at most {most} ms");
            }
        }
    }
}

/// The old feed removed and the new one added in one block: one crossfade, in
/// either order. The same sound on both is heard unchanged.
#[test]
fn a_feed_removed_as_another_comes_is_faded_once() {
    for block in [32usize, 64, 480] {
        for remove_first in [true, false] {
            for level in [0.5f32, -0.5] {
                let (mut sim, _) = a_plays(block, false, 3);
                let b = sim.sender(1, ChannelSet::ALL, level, false);
                sim.run_ms(300);
                let feed = sim.feed(&b, 2, 0);
                let from = sim.out.len();
                let remove = MixerCommand::Remove(FeedId(1));
                if remove_first {
                    sim.commands.try_send(remove).unwrap();
                    sim.add(2, feed);
                } else {
                    sim.add(2, feed);
                    sim.commands.try_send(remove).unwrap();
                }
                sim.run_ms(50);
                assert_eq!(sim.mixer.feeds.len(), 1, "the old one has gone");
                let fade = &sim.mixer.feeds[0].fade;
                for (at, sample) in sim.out[from..].iter().enumerate() {
                    let gain = fade.get(at).copied().unwrap_or(1.0);
                    let wanted = 0.5 * (1.0 - gain) + level * gain;
                    assert!(
                        (sample - wanted).abs() < 1e-5,
                        "blocks of {block}, {level}: {sample} at {at}, not {wanted}"
                    );
                }
            }
        }
    }
}

/// Once a feed is said to have begun, the feed before it and its channels can
/// go in the same moment: nobody hears them any more.
#[test]
fn what_was_before_can_go_when_a_feed_has_begun() {
    for block in [32usize, 64, 128, 480] {
        let mut sim = Sim::new(48_000, block, Card::Quiet, false, 3);
        let reader = sim.sender(2, ChannelSet::of([0, 1]), 0.5, false);
        let channels = sim.senders[0].writer.channels();
        sim.run_ms(500);
        let feed = sim.feed(&reader, 0, 0);
        sim.add(1, feed);
        sim.run_ms(300);
        let feed = sim.feed(&reader, 0, 1);
        let stats = sim.add(2, feed);
        let from = sim.out.len();
        while stats.start() != FeedStart::Began {
            sim.run(1);
        }
        sim.commands
            .try_send(MixerCommand::Remove(FeedId(1)))
            .unwrap();
        channels.set(ChannelSet::of([1])).unwrap();
        sim.run_ms(50);
        for sample in &sim.out[from..] {
            assert!((sample - 0.5).abs() < 1e-5, "blocks of {block}: {sample}");
        }
    }
}

/// A sender's packets through the real receiver, and its own clock.
struct Real {
    receiver: receiver::Receiver,
    sender: Packetizer,
    clock: StreamClock,
    own: Arc<Own>,
    /// Timed by its own packets, the timestamps counted on from here.
    packets: bool,
    timestamp: u32,
    due: i64,
    packet: Vec<u8>,
}

impl Real {
    fn new(packets: bool) -> Real {
        let config = ReceiverConfig::new(97, Encoding::L24, 1, 48_000, 65_536);
        Real {
            receiver: receiver::Receiver::new(config),
            sender: Packetizer::new(97, Encoding::L24, 1, 5, 7),
            clock: StreamClock::new(48_000, false),
            own: Arc::default(),
            packets,
            timestamp: 1_000_000,
            due: 0,
            packet: Vec::new(),
        }
    }

    fn run_ms(&mut self, sim: &mut Sim, ms: usize, level: f32) {
        for _ in 0..(ms * 48).div_ceil(sim.block) {
            let now = sim.play_ns() - sim.base_ns;
            while self.due + MS <= now {
                let timestamp = match self.packets {
                    true => self.timestamp,
                    false => sim.media.timestamp(sim.frame_at(self.due)),
                };
                self.sender
                    .packet(timestamp, &[level; 48], &mut self.packet);
                self.due += MS;
                if let Ok(Some(taken)) = self.receiver.push(&self.packet, self.due, None) {
                    self.clock.packet(self.due, taken);
                    self.own.told(&self.clock);
                }
                self.timestamp = self.timestamp.wrapping_add(48);
            }
            sim.run(1);
        }
    }

    fn feed(&self, sim: &Sim) -> Box<FeedState> {
        let (clock, offset): (Arc<dyn ClockSource>, _) = match self.packets {
            true => (self.own.clone(), LinkOffset::told(48_000, 2_880)),
            false => (sim.ptp.clone(), LinkOffset::automatic(48_000, 480)),
        };
        let (reader, map) = (self.receiver.reader(), vec![Some(0)]);
        let config = FeedConfig::new(reader, clock, sim.media, offset, 1, map);
        feed_state(config, 48_000, 1).unwrap()
    }
}

/// A sender replaced by another (a new SSRC), which the receiver takes for the
/// stream's after 50 packets: a feed added meanwhile plays nothing of the old
/// one, and the new one from its beginning.
#[test]
fn a_new_feed_plays_nothing_of_a_sender_that_was_replaced() {
    for block in [48usize, 480] {
        for after_ms in [0usize, 10, 20, 40, 60] {
            let mut sim = Sim::new(48_000, block, Card::Quiet, false, 3);
            let mut real = Real::new(false);
            real.run_ms(&mut sim, 1_500, -0.7);
            real.sender = Packetizer::new(97, Encoding::L24, 1, 6, 900);
            real.run_ms(&mut sim, after_ms + 10, 0.5);
            let feed = real.feed(&sim);
            sim.add(1, feed);
            let from = sim.out.len();
            real.run_ms(&mut sim, 400, 0.5);
            let old = sim.out[from..].iter().filter(|s| **s < 0.0).count();
            assert_eq!(old, 0, "blocks of {block}, added after {after_ms} ms");
            first_sound(&sim, from, 0.5);
        }
    }
}

/// A sender that pauses, and goes on with the next timestamp: nobody hears
/// again what it sent before the pause, neither a new feed nor one that plays.
#[test]
fn what_was_sent_before_a_pause_is_not_heard_after_it() {
    for pause_ms in [1_100usize, 3_000, 8_000] {
        for playing in [true, false] {
            for after_ms in [10usize, 60] {
                let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 3);
                let mut real = Real::new(true);
                real.run_ms(&mut sim, 500, -0.7);
                if playing {
                    let feed = real.feed(&sim);
                    sim.add(1, feed);
                }
                real.run_ms(&mut sim, 1_000, -0.7);
                sim.run_ms(pause_ms);
                real.due = sim.play_ns() - sim.base_ns;
                let mut from = sim.out.len();
                real.run_ms(&mut sim, after_ms, 0.5);
                if !playing {
                    from = sim.out.len();
                    let feed = real.feed(&sim);
                    sim.add(1, feed);
                }
                real.run_ms(&mut sim, 600, 0.5);
                // What comes in at once rings a little below 0.
                let old = sim.out[from..].iter().filter(|s| **s < -0.1).count();
                assert_eq!(
                    sim.ms(old),
                    0.0,
                    "a pause of {pause_ms} ms, playing {playing}, {after_ms} ms after"
                );
                assert!((sim.out.last().unwrap() - 0.5).abs() < 1e-5);
                assert_eq!(real.receiver.counts().restarts(), 0);
            }
        }
    }
}

/// Nor when the packets it goes on with have new numbers, or are said to be
/// another sender's, or the first of them are lost: a feed that plays.
#[test]
fn nor_when_it_comes_back_with_other_headers() {
    for (what, ssrc, sequence, lost) in [
        ("the first five lost", 5, None, 5u32),
        ("new sequence numbers", 5, Some(40_000), 0),
        ("a new SSRC", 6, Some(40_000), 0),
    ] {
        let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 3);
        let mut real = Real::new(true);
        real.run_ms(&mut sim, 500, -0.7);
        let feed = real.feed(&sim);
        sim.add(1, feed);
        real.run_ms(&mut sim, 1_000, -0.7);
        sim.run_ms(3_000);
        real.due = sim.play_ns() - sim.base_ns;
        for _ in 0..lost {
            real.sender
                .packet(real.timestamp, &[0.5; 48], &mut real.packet);
            real.timestamp += 48;
        }
        if let Some(sequence) = sequence {
            real.sender = Packetizer::new(97, Encoding::L24, 1, ssrc, sequence);
        }
        let from = sim.out.len();
        real.run_ms(&mut sim, 1_000, 0.5);
        let old = sim.out[from..].iter().filter(|s| **s < -0.1).count();
        assert_eq!(sim.ms(old), 0.0, "{what}");
        assert!((sim.out.last().unwrap() - 0.5).abs() < 1e-5, "{what}");
    }
}

/// A stream retimed from PTP to its own packets has a new clock on a full
/// buffer: it is the clock that is listened to.
#[test]
fn a_new_clock_on_a_full_buffer_is_listened_to() {
    for (old_ms, listens) in [(5usize, true), (50, true), (150, true), (300, false)] {
        let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 3);
        let reader = sim.sender(1, ChannelSet::ALL, 0.5, true);
        sim.run_ms(1_000);
        sim.senders[0].recovered.as_mut().unwrap().0 = StreamClock::new(48_000, false);
        sim.run_ms(old_ms);
        let feed = sim.feed(&reader, 0, 0);
        sim.add(1, feed);
        let from = sim.out.len();
        sim.run_ms(500);
        let took = first_sound(&sim, from, 0.5);
        assert_eq!(took >= 190.0, listens, "{old_ms} ms old: {took}");
        assert!(listens || took == 0.0);
    }
}

/// A clock that begins again between two feeds' turns in one block.
struct Turns(Own, std::sync::atomic::AtomicBool);

impl ClockSource for Turns {
    fn clock(&self) -> Option<ClockModel> {
        self.0.clock()
    }
    fn try_clock(&self) -> Option<Option<ClockModel>> {
        self.0.try_clock()
    }
    fn stream_timed(&self) -> Option<bool> {
        Some(true)
    }
    fn began_ns(&self) -> Option<i64> {
        let turn = self.1.fetch_xor(true, Ordering::Relaxed);
        self.0
            .began_ns()
            .map(|at| at + i64::from(turn) * 1_000_000 * MS)
    }
}

/// Two feeds of one stream added together (left and right, say) begin by the
/// same knowledge of the card, and so at the same delay, for good.
#[test]
fn feeds_added_together_are_at_one_delay() {
    for seed in 0..WORLDS + 3 {
        let mut sim = Sim::new(48_000, 480, Card::Jitter(3 * MS), false, seed);
        let reader = sim.sender(1, ChannelSet::ALL, 0.5, true);
        let turns = Arc::new(Turns(Own::default(), Default::default()));
        sim.run_ms(1_000);
        turns.0.told(&sim.senders[0].recovered.as_ref().unwrap().0);
        for id in [1, 2] {
            let offset = LinkOffset::told(48_000, 2_880);
            let config = FeedConfig::new(
                reader.clone(),
                turns.clone(),
                sim.media,
                offset,
                1,
                vec![Some(0)],
            );
            let feed = feed_state(config, 48_000, 1).unwrap();
            sim.add(id, feed);
        }
        sim.run_ms(1_000);
        assert_eq!(sim.delay_ms(0), sim.delay_ms(1), "seed {seed}");
    }
}

/// ms until the feed `stats` is of has begun, if it does within `most_ms`.
fn begins_in(sim: &mut Sim, stats: &PlayerStats, most_ms: usize) -> Option<f64> {
    let mut waited = 0;
    while stats.start() != FeedStart::Began {
        if waited > most_ms * 48 {
            return None;
        }
        sim.run(1);
        waited += sim.block;
    }
    Some(sim.ms(waited))
}

/// What a poor stream is like.
#[derive(Clone, Copy, Debug)]
enum Poor {
    /// One packet of so many never comes; the frames of a packet.
    Every(i64, i64),
    /// So many of a hundred, by chance; the frames of a packet.
    Chance(i64, i64),
    /// A pair, whose allowance is fixed, that comes so much later than that.
    LatePair(i64),
}

impl Poor {
    fn feed(self, sim: &mut Sim, reader: &RingReader) -> Box<FeedState> {
        let sender = &mut sim.senders[1];
        let mut offset = None;
        match self {
            Poor::Every(every, packet) => (sender.every, sender.packet) = (every, packet),
            Poor::Chance(loss, packet) => (sender.loss, sender.packet) = (loss, packet),
            Poor::LatePair(late) => {
                sender.delay_ns = 20 * MS + late;
                sender.late_ns = MS / 10;
                offset = Some(LinkOffset::redundant(48_000, 960, 12_000));
            }
        }
        sim.run_ms(500);
        sim.feed_at(reader, 1, 0, offset)
    }
}

/// B is there, but poor: it is never whole, and never will be. What plays goes
/// on for 2 s of B's packets, and then B has the output, holes and all. Where
/// A's stream has died there is nothing to wait for.
#[test]
fn a_poor_stream_takes_its_output_after_two_seconds() {
    let poor = [
        Poor::Every(2, 48),
        Poor::Every(3, 48),
        Poor::Every(5, 48),
        Poor::Every(10, 48),
        Poor::Every(5, 6),
        Poor::Chance(30, 6),
        Poor::LatePair(MS),
    ];
    for kind in poor {
        for packets in [false, true] {
            if packets && matches!(kind, Poor::LatePair(_)) {
                continue;
            }
            for block in [32usize, 480, 1_024] {
                for dead in [false, true] {
                    let (mut sim, b) = a_plays(block, packets, 4);
                    let feed = kind.feed(&mut sim, &b);
                    if dead {
                        sim.senders[0].next += 3_600 * 48_000;
                        sim.run_ms(6_000);
                    }
                    let from = sim.out.len();
                    let stats = sim.add(2, feed);
                    let what =
                        format!("{kind:?}, packets {packets}, blocks of {block}, A dead {dead}");
                    let most = if dead { 300 } else { 2_300 };
                    let took = begins_in(&mut sim, &stats, most);
                    assert!(took.is_some(), "{what}: never");
                    println!("{what}: {:.0} ms", took.unwrap());
                    if !dead {
                        // A as it was, up to the 5 ms and a block of the change.
                        let change = sim.out.len() - from - 2 * block - 240;
                        assert!(sim.out[from..][..change]
                            .iter()
                            .all(|s| (s - 0.5).abs() < 1e-5));
                    }
                }
            }
        }
    }
}

/// But not one that brings next to nothing: with less than half of its audio it
/// never takes an output from a stream that is heard. It does from one that has
/// died, and within a second and a half of being whole again.
#[test]
fn a_stream_of_a_few_packets_takes_nothing_from_a_whole_one() {
    // One packet of so many comes; the frames of a packet; blocks.
    for (one_of, packet, packets) in [
        (200, 48, false),
        (200, 48, true),
        (20, 48, false),
        (10, 480, true),
        (3, 48, false),
        (3, 48, true),
    ] {
        for block in [32usize, 480, 1_024] {
            for dead in [false, true] {
                let what =
                    format!("1 of {one_of}, packets {packets}, blocks of {block}, A dead {dead}");
                let (mut sim, b) = a_plays(block, packets, 6);
                (sim.senders[1].only, sim.senders[1].packet) = (one_of, packet);
                sim.run_ms(500);
                let feed = sim.feed(&b, 1, 0);
                if dead {
                    sim.senders[0].next += 3_600 * 48_000;
                    sim.run_ms(6_000);
                }
                let stats = sim.add(2, feed);
                let from = sim.out.len();
                if dead {
                    assert!(begins_in(&mut sim, &stats, 600).is_some(), "{what}");
                    continue;
                }
                sim.run_ms(6_000);
                assert_eq!(stats.start(), FeedStart::Waiting, "{what}");
                assert!(
                    sim.out[from..].iter().all(|s| (s - 0.5).abs() < 1e-5),
                    "{what}"
                );
                sim.senders[1].only = 0;
                let took = begins_in(&mut sim, &stats, 1_500);
                assert!(took.is_some(), "{what}: whole, and never");
            }
        }
    }
}

/// The 2 s are of packets that come: a gap begins them anew, and at the end of
/// one nobody begins.
#[test]
fn the_two_seconds_are_counted_anew_after_a_gap() {
    for packets in [false, true] {
        let (mut sim, b) = a_plays(480, packets, 5);
        let feed = Poor::Every(3, 48).feed(&mut sim, &b);
        let stats = sim.add(2, feed);
        let from = sim.out.len();
        for _ in 0..4 {
            sim.run_ms(1_500);
            sim.senders[1].next += 600 * 48;
            sim.run_ms(600);
        }
        assert_eq!(stats.start(), FeedStart::Waiting);
        assert!(sim.out[from..].iter().all(|s| (s - 0.5).abs() < 1e-5));
        let took = begins_in(&mut sim, &stats, 2_300).unwrap();
        assert!(took >= 1_900.0, "packets {packets}: {took}");
    }
}

/// A stream of which nothing comes takes no output, not even from one that has
/// died: that one is heard again if it comes back.
#[test]
fn a_stream_without_packets_takes_nothing_from_a_dead_one() {
    for packets in [false, true] {
        let (mut sim, b) = a_plays(480, packets, 6);
        for sender in &mut sim.senders {
            sender.next += 20_000 * 48;
        }
        sim.run_ms(8_000);
        let feed = sim.feed(&b, 1, 0);
        let stats = sim.add(2, feed);
        sim.run_ms(5_000);
        assert_eq!(stats.start(), FeedStart::Waiting);
        sim.senders[1].next += 3_600 * 48_000;
        sim.run_ms(8_000);
        assert_eq!(stats.start(), FeedStart::Waiting);
        assert!((sim.out.last().unwrap() - 0.5).abs() < 1e-5, "A is back");
    }
}

/// The output closed, a feed that waited in it says that it never began, taken
/// in by the mixer or not; one that had begun says that.
#[test]
fn a_feed_whose_output_is_closed_never_began() {
    let (mut sim, b) = a_plays(480, false, 7);
    sim.senders[1].next += 3_600 * 48_000;
    let feed = sim.feed(&b, 1, 0);
    let begun = sim.mixer.feeds[0].stats();
    let waits = sim.add(2, feed);
    sim.run_ms(300);
    let feed = sim.feed(&b, 1, 0);
    let queued = sim.add(3, feed);
    assert_eq!(waits.start(), FeedStart::Waiting);
    drop(sim);
    assert_eq!(begun.start(), FeedStart::Began);
    assert_eq!(waits.start(), FeedStart::Never);
    assert_eq!(queued.start(), FeedStart::Never);
}
