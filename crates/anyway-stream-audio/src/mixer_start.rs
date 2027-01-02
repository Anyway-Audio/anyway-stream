// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How soon a new feed sounds, and that nothing wrong is heard for it: a
//! simulated card whose delay wanders, streams that come in packets, and
//! feeds added at random, each run twice: as it is, and with every feed
//! learning the card anew (`as_before`), as it was up to 0.1.0-beta.15.
//!
//! `START_CASES` (feeds added to the wandering card, for each kind),
//! `START_SEED`, `START_TIMES` (adds for each figure of the time to sound) and
//! `START_SECONDS` (how long the played position is followed) make a long run,
//! in a release build.
use super::*;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

use anyway_stream::ring::{ring_of, ChannelSet, RingWriter};
use anyway_stream::stream_clock::{SharedStreamClock, StreamClock};

const PTP: i64 = 1_797_000_000_000_000_000;
const MS: i64 = 1_000_000;

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Rng {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        (0..4).for_each(|_| {
            rng.next(2);
        });
        rng
    }
    fn next(&mut self, below: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % below.max(1) as u64) as i64
    }
}

fn env(name: &str, default: u64) -> u64 {
    let set = std::env::var(name).ok().and_then(|s| s.parse().ok());
    set.unwrap_or(default)
}

/// How a card's delay behaves, in ns from its base.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Card {
    Quiet,
    /// Each block is asked for up to this much earlier.
    Jitter(i64),
    /// It says the same delay each time, and is up to this much late asking,
    /// so that its time seems to move, as PipeWire's does.
    Wakes(i64),
    /// 4 ms up and down in 7 s, 1 ms of jitter, now and then an odd block
    /// (20 ms), a step to another delay (0 to 12 ms), and an underrun.
    Wanders,
}

/// A stream's own clock, which says that it is one, as a session's does.
#[derive(Default)]
struct Own(SharedStreamClock);

impl ClockSource for Own {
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
        self.0.began_ns()
    }
}

impl Own {
    fn told(&self, clock: &StreamClock) {
        self.0.publish_from(clock);
    }
}

/// A sender of one level on every channel: what is heard says whose it is.
struct Sender {
    writer: RingWriter,
    channels: usize,
    level: f32,
    /// A tone of 997 Hz of that level instead.
    tone: bool,
    /// The next packet's first frame.
    next: i64,
    /// Each packet comes up to this much late.
    late_ns: i64,
    /// Of a hundred packets, how many never come; and one of so many, always
    /// (0 for none).
    loss: i64,
    every: i64,
    /// Or only one of so many comes (0 for all).
    only: i64,
    /// The frames of a packet, and how late each one comes at the least.
    packet: i64,
    delay_ns: i64,
    /// Its own clock, if it is timed by its packets.
    recovered: Option<(StreamClock, Arc<Own>)>,
}

struct Sim {
    mixer: Mixer,
    commands: SyncSender<MixerCommand>,
    retired: Receiver<Box<FeedState>>,
    ptp: Arc<SharedStreamClock>,
    media: MediaClock,
    rate: u32,
    block: usize,
    /// Device frames played, and the time underruns took.
    played: i64,
    lost_ns: i64,
    card: Card,
    base_ns: i64,
    step_ns: i64,
    random: Rng,
    senders: Vec<Sender>,
    out: Vec<f32>,
}

impl Sim {
    fn new(rate: u32, block: usize, card: Card, as_before: bool, seed: u64) -> Sim {
        let (commands, command_rx) = sync_channel(128);
        let (retired_tx, retired) = sync_channel(128);
        let ptp = Arc::new(SharedStreamClock::new());
        ptp.publish(Some(ClockModel::fixed(0, PTP)));
        let mut mixer = Mixer::new(1, rate, command_rx, retired_tx);
        mixer.known.card.as_before = as_before;
        Sim {
            mixer,
            commands,
            retired,
            ptp,
            media: MediaClock {
                sample_rate: rate,
                offset: 0,
            },
            rate,
            block,
            played: 0,
            lost_ns: 0,
            card,
            // Two blocks and 1 ms.
            base_ns: 2 * block as i64 * 1_000_000_000 / i64::from(rate) + MS,
            step_ns: 0,
            random: Rng::new(seed),
            senders: Vec::new(),
            out: Vec::new(),
        }
    }

    /// When the next block's first frame is played (local time).
    fn play_ns(&self) -> i64 {
        self.lost_ns + self.played * 1_000_000_000 / i64::from(self.rate)
    }

    fn frame_at(&self, local_ns: i64) -> i64 {
        self.media.frame(PTP + local_ns)
    }

    /// A sender whose first packet is sent when the next block is played;
    /// a reader of its `used` channels.
    fn sender(
        &mut self,
        channels: usize,
        used: ChannelSet,
        level: f32,
        packets: bool,
    ) -> RingReader {
        let (writer, reader) = ring_of(channels, self.rate as usize, used).unwrap();
        self.senders.push(Sender {
            writer,
            channels,
            level,
            tone: false,
            next: self.frame_at(self.play_ns()),
            late_ns: MS / 2,
            loss: 0,
            every: 0,
            only: 0,
            packet: i64::from(self.rate) / 1000,
            delay_ns: 0,
            recovered: packets.then(|| (StreamClock::new(self.rate, false), Arc::default())),
        });
        reader
    }

    fn feed(&self, reader: &RingReader, sender: usize, channel: u16) -> Box<FeedState> {
        self.feed_at(reader, sender, channel, None)
    }

    /// The same with an offset of its own.
    fn feed_at(
        &self,
        reader: &RingReader,
        sender: usize,
        channel: u16,
        chosen: Option<LinkOffset>,
    ) -> Box<FeedState> {
        let sender = &self.senders[sender];
        let frames = |ms: u32| ms * self.rate / 1000;
        let (clock, offset): (Arc<dyn ClockSource>, _) = match &sender.recovered {
            Some((_, shared)) => (shared.clone(), LinkOffset::told(self.rate, frames(60))),
            None => (
                self.ptp.clone(),
                LinkOffset::automatic(self.rate, frames(10)),
            ),
        };
        let offset = chosen.unwrap_or(offset);
        let map = vec![Some(channel)];
        let config = FeedConfig::new(
            reader.clone(),
            clock,
            self.media,
            offset,
            sender.channels,
            map,
        );
        feed_state(config, self.rate, 1).unwrap()
    }

    fn add(&mut self, id: u32, feed: Box<FeedState>) -> Arc<PlayerStats> {
        let stats = feed.stats();
        let add = MixerCommand::Add(FeedId(id), feed);
        self.commands.try_send(add).unwrap();
        stats
    }

    /// How far ahead the next block is asked for.
    fn ahead_ns(&mut self) -> i64 {
        let (base, at) = (self.base_ns, self.play_ns());
        match self.card {
            Card::Quiet | Card::Wakes(_) => base,
            Card::Jitter(most) => base + self.random.next(most),
            Card::Wanders => {
                // Once in so many ms, whatever the block.
                let ms = i64::from(self.rate) / 1000;
                let once_in = |r: &mut Rng, every: i64, block: i64| r.next(every * ms) < block;
                let block = self.block as i64;
                if once_in(&mut self.random, 4_000, block) {
                    self.step_ns = self.random.next(12 * MS);
                }
                if once_in(&mut self.random, 10_000, block) {
                    self.lost_ns += 8 * MS + self.random.next(30 * MS);
                }
                let odd = i64::from(once_in(&mut self.random, 3_000, block)) * 20 * MS;
                let turn = at as f64 / 7e9 * std::f64::consts::TAU;
                let wander = ((1.0 + turn.sin()) * 2.0 * MS as f64) as i64;
                base + self.step_ns + wander + odd + self.random.next(MS)
            }
        }
    }

    /// Everything sent and arrived by `now` goes into the rings.
    fn receive(&mut self, now_ns: i64) {
        for sender in &mut self.senders {
            let packet = sender.packet;
            loop {
                let sent = i128::from(sender.next + packet) * 1_000_000_000;
                let sent = (sent / i128::from(self.rate)) as i64 - PTP;
                // The same packet is as late whenever it is looked at.
                let late = sender.delay_ns + Rng::new(sender.next as u64).next(sender.late_ns);
                if sent + late > now_ns {
                    break;
                }
                let number = sender.next / packet;
                let regular = sender.every > 0 && number % sender.every == 0
                    || sender.only > 0 && number % sender.only != 0;
                if regular || Rng::new(!sender.next as u64).next(100) < sender.loss {
                    sender.next += packet;
                    continue;
                }
                let timestamp = self.media.timestamp(sender.next);
                let mut samples = vec![sender.level; packet as usize * sender.channels];
                if sender.tone {
                    for (n, frame) in samples.chunks_mut(sender.channels).enumerate() {
                        let at = (sender.next + n as i64).rem_euclid(i64::from(self.rate));
                        let turns = at as f64 * 997.0 / f64::from(self.rate);
                        let wave = (turns * std::f64::consts::TAU).sin() as f32;
                        frame.iter_mut().for_each(|sample| *sample *= wave);
                    }
                }
                sender.writer.put(timestamp, &samples);
                if let Some((clock, shared)) = &mut sender.recovered {
                    clock.packet(sent + late, timestamp);
                    shared.told(clock);
                }
                sender.next += packet;
            }
        }
    }

    fn run(&mut self, blocks: usize) {
        let mut data = vec![0.0; self.block];
        for _ in 0..blocks {
            let ahead = self.ahead_ns();
            let play = self.play_ns()
                + match self.card {
                    Card::Wakes(most) => self.random.next(most),
                    _ => 0,
                };
            self.receive(play - ahead);
            data.fill(9.0);
            self.mixer.render(&mut data, play, ahead);
            self.out.extend(&data);
            self.played += self.block as i64;
        }
    }

    fn run_ms(&mut self, ms: usize) {
        self.run((ms * self.rate as usize / 1000).div_ceil(self.block));
    }

    fn ms(&self, frames: usize) -> f64 {
        frames as f64 * 1e3 / f64::from(self.rate)
    }

    /// How far the feed at `index` reads from where the media clock is, in
    /// ms: its delay as played.
    fn delay_ms(&self, index: usize) -> f64 {
        let (next, fraction) = self.mixer.feeds[index].playout.position().unwrap();
        let (now, part) = self.media.position(PTP + self.play_ns());
        let behind = self.media.timestamp(now).wrapping_sub(next) as i32;
        (f64::from(behind) + part - fraction) * 1e3 / f64::from(self.rate)
    }
}

/// ms from the add to the first sound, and whether all is whole from there.
fn first_sound(sim: &Sim, from: usize, level: f32) -> f64 {
    let heard = &sim.out[from..];
    let first = heard.iter().position(|s| *s != 0.0).expect("it sounds");
    // Faded in within 5 ms, and then level with no hole.
    for (at, sample) in heard[first + sim.rate as usize / 200..].iter().enumerate() {
        assert!(
            (sample - level).abs() < 1e-3,
            "{sample} at {at} after the fade"
        );
    }
    sim.ms(first)
}

/// The figures of the change: how long a feed takes to sound, on a card that
/// runs, before and now.
#[test]
fn a_new_feed_sounds_without_learning_the_card_again() {
    let times = env("START_TIMES", 1);
    println!("ms from add to sound, median / worst: stream received already, new stream");
    for packets in [false, true] {
        for rate in [48_000u32, 96_000] {
            for block in [32usize, 64, 128, 256, 512, 1_024] {
                for card in [Card::Quiet, Card::Jitter(3 * MS), Card::Wakes(3 * MS)] {
                    let mut said = String::new();
                    let mut before = 0.0;
                    for (received, as_before) in
                        [(true, true), (true, false), (false, true), (false, false)]
                    {
                        let mut took: Vec<f64> = (0..times)
                            .map(|seed| {
                                let mut sim = Sim::new(rate, block, card, as_before, seed);
                                sim.run_ms(500 + seed as usize * 3);
                                let reader = sim.sender(1, ChannelSet::ALL, 0.5, packets);
                                if received {
                                    sim.run_ms(400);
                                }
                                let feed = sim.feed(&reader, 0, 0);
                                sim.add(1, feed);
                                let from = sim.out.len();
                                sim.run_ms(700);
                                first_sound(&sim, from, 0.5)
                            })
                            .collect();
                        took.sort_by(f64::total_cmp);
                        let (median, worst) = (took[took.len() / 2], took[took.len() - 1]);
                        said += &format!("  {median:.0}/{worst:.0}");
                        let block_ms = block as f64 * 1e3 / f64::from(rate);
                        // The card's own two blocks, its jitter and 1 ms.
                        let card = 2.0 * block_ms + 4.0;
                        let most = match (as_before, received) {
                            (true, _) => {
                                before = worst;
                                continue;
                            }
                            (false, true) => 0.001,
                            // Its clock is new, and is listened to.
                            (false, false) if packets => before,
                            (false, false) => 10.0 + card + 3.0 * block_ms + 5.0,
                        };
                        assert!(worst <= most, "{rate} {block} {card}: {worst} over {most}");
                    }
                    let timed = if packets { "packets" } else { "PTP" };
                    println!(
                        "{timed} {rate} blocks of {block} {card:?} (before now, before now):{said}"
                    );
                }
            }
        }
    }
}

/// On a card just opened a feed still learns it, for what is left of 200 ms.
#[test]
fn a_card_just_opened_is_still_learned() {
    for ran_ms in [0usize, 50, 100, 150, 200, 300] {
        let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 1);
        let reader = sim.sender(1, ChannelSet::ALL, 0.5, false);
        // Received long before the card was opened.
        sim.lost_ns += 500 * MS;
        sim.receive(500 * MS - 30 * MS);
        sim.run_ms(ran_ms);
        let feed = sim.feed(&reader, 0, 0);
        sim.add(1, feed);
        let from = sim.out.len();
        sim.run_ms(400);
        let left = 190usize.saturating_sub(ran_ms) as f64;
        assert_eq!(first_sound(&sim, from, 0.5), left, "after {ran_ms} ms");
    }
}

/// Where a feed plays is what it was: the same place 1 s, 5 s and (asked for)
/// 60 s after it was added, to the frame on a steady card, and as near as two feeds that
/// both learned it on one that jitters.
#[test]
fn a_feed_plays_where_it_did_before() {
    let last = (env("START_SECONDS", 6).max(6) as usize - 5) * 1_000;
    for packets in [false, true] {
        for (rate, block) in [(48_000u32, 64usize), (48_000, 480), (96_000, 512)] {
            for card in [Card::Quiet, Card::Jitter(3 * MS), Card::Wakes(MS)] {
                let delays = |as_before: bool| {
                    let mut sim = Sim::new(rate, block, card, as_before, 5);
                    let reader = sim.sender(1, ChannelSet::ALL, 0.5, packets);
                    sim.run_ms(1_000);
                    let feed = sim.feed(&reader, 0, 0);
                    let stats = sim.add(1, feed);
                    let mut delays = Vec::new();
                    for ms in [1_000, 4_000, last] {
                        sim.run_ms(ms);
                        delays.push(sim.delay_ms(0));
                    }
                    assert_eq!(
                        (
                            stats.resyncs.load(Ordering::Relaxed),
                            stats.offset().unwrap().1
                        ),
                        (0, 0)
                    );
                    delays
                };
                let (before, now) = (delays(true), delays(false));
                println!("packets {packets}, {rate}, {block}, {card:?}: ms behind after 1 s, 5 s and the last: before {before:.3?}, now {now:.3?}");
                let most = if card == Card::Quiet { 0.001 } else { 0.5 };
                for (before, now) in before.iter().zip(&now) {
                    assert!((before - now).abs() <= most, "{before} {now}");
                }
            }
        }
    }
}

/// And it sounds the same from when the feed that listened is heard too: bit
/// for bit where a block is a whole number of ns, and else but for the
/// rounding of the time each began at.
#[test]
fn a_feed_sounds_as_it_did_before() {
    for packets in [false, true] {
        for (rate, block) in [(48_000u32, 64usize), (48_000, 480), (96_000, 512)] {
            let sound = |as_before: bool| {
                let mut sim = Sim::new(rate, block, Card::Quiet, as_before, 5);
                let reader = sim.sender(1, ChannelSet::ALL, 0.5, packets);
                sim.senders[0].tone = true;
                sim.run_ms(1_000);
                let feed = sim.feed(&reader, 0, 0);
                sim.add(1, feed);
                let from = sim.out.len();
                sim.run_ms(2_000);
                sim.out.split_off(from)
            };
            let (before, now) = (sound(true), sound(false));
            let both = rate as usize * 3 / 10;
            assert!(now[..both].iter().any(|s| s.abs() > 0.49));
            let pairs = before[both..].iter().zip(&now[both..]);
            let apart = pairs.map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            println!("packets {packets}, {rate}, {block}: at most {apart:e} apart");
            let whole = (block as u64 * 1_000_000_000).is_multiple_of(u64::from(rate));
            assert!(apart <= if whole { 0.0 } else { 1e-5 }, "{apart}");
        }
    }
}

/// What the first block costs with 64 feeds added at once, on a card known
/// from blocks of 32 frames. It measures and says.
#[test]
#[ignore = "a measurement"]
fn cost_of_64_feeds_that_begin_at_once() {
    for packets in [false, true] {
        for as_before in [true, false] {
            let (mut first, mut later) = (f64::MAX, f64::MAX);
            for seed in 0..50 {
                let mut sim = Sim::new(48_000, 32, Card::Quiet, as_before, seed);
                let reader = sim.sender(1, ChannelSet::ALL, 0.5, packets);
                sim.run_ms(500);
                for id in 0..64 {
                    let feed = sim.feed(&reader, 0, 0);
                    sim.add(id, feed);
                }
                let block = |sim: &mut Sim| {
                    let mut data = [0.0; 32];
                    let ahead = sim.ahead_ns();
                    let play = sim.play_ns();
                    sim.receive(play - ahead);
                    let began = std::time::Instant::now();
                    sim.mixer.render(&mut data, play, ahead);
                    let took = began.elapsed().as_secs_f64() * 1e6;
                    std::hint::black_box(&data);
                    sim.played += 32;
                    took
                };
                first = first.min(block(&mut sim));
                sim.run_ms(400);
                (0..400).for_each(|_| later = later.min(block(&mut sim)));
            }
            println!("packets {packets}, as before {as_before}: first block {first:.1} us, one later {later:.1} us, of 667");
        }
    }
}

/// What went wrong with feeds on a card whose delay wanders, in the 2 s after
/// each was added.
#[derive(Debug, Default)]
struct Wrong {
    feeds: u64,
    raised: u64,
    resyncs: u64,
    holes: u64,
    most_ppm: f64,
    /// Sum of the delays 2 s after the add.
    delay_ms: f64,
    to_sound_ms: f64,
}

fn on_a_wandering_card(
    cases: u64,
    seed: u64,
    as_before: bool,
    packets: bool,
    block: usize,
) -> Wrong {
    let mut wrong = Wrong::default();
    let mut sim = Sim::new(48_000, block, Card::Wanders, as_before, seed);
    let mut random = Rng::new(seed ^ 0xadd);
    let reader = sim.sender(1, ChannelSet::ALL, 0.5, packets);
    sim.run_ms(6_000);
    for id in 0..cases as u32 {
        sim.run_ms(random.next(400) as usize);
        let feed = sim.feed(&reader, 0, 0);
        let stats = sim.add(id, feed);
        let mut waited = 0;
        while stats.start() != FeedStart::Began {
            sim.run(1);
            waited += block;
            assert!(waited < 48_000, "feed {id} never began");
        }
        wrong.to_sound_ms += sim.ms(waited - block);
        let silent = stats.delivery().silent_frames;
        for _ in 0..40 {
            sim.run_ms(50);
            wrong.most_ppm = wrong.most_ppm.max(stats.read().0.abs());
        }
        wrong.feeds += 1;
        wrong.raised += u64::from(stats.offset().unwrap().1 > 0);
        wrong.resyncs += u64::from(stats.read().2 > 0);
        wrong.holes += u64::from(stats.delivery().silent_frames > silent);
        wrong.delay_ms += sim.delay_ms(0);
        sim.commands
            .try_send(MixerCommand::Remove(FeedId(id)))
            .unwrap();
        sim.run_ms(30);
        while sim.retired.try_recv().is_ok() {}
        assert!(sim.mixer.feeds.is_empty());
        sim.out.clear();
    }
    let each = wrong.feeds as f64;
    wrong.delay_ms /= each;
    wrong.to_sound_ms /= each;
    wrong
}

/// A card that wanders, steps, underruns and has odd blocks: a feed that did
/// not listen to it is no more often wrong than one that did.
#[test]
fn a_wandering_card_does_no_more_harm_than_before() {
    let cases = env("START_CASES", 3);
    let seed = env("START_SEED", 1);
    let (mut raised, mut holes) = ([0, 0], [0, 0]);
    for packets in [false, true] {
        for block in [64, 480, 1_024] {
            for (which, as_before) in [true, false].into_iter().enumerate() {
                let wrong = on_a_wandering_card(cases, seed, as_before, packets, block);
                let name = if as_before { "before" } else { "now" };
                println!("packets {packets}, blocks of {block}, {name}: {wrong:.2?}");
                raised[which] += wrong.raised;
                holes[which] += wrong.holes;
                assert!(wrong.most_ppm <= 1_000.1);
            }
        }
    }
    println!("feeds raised: {raised:?}, with a hole: {holes:?} (before, now)");
    // By more than chance: three standard deviations and a little.
    let within = |[before, now]: [u64; 2]| {
        now as f64 <= before as f64 + 3.0 * (2.0 * before as f64).sqrt() + 5.0
    };
    assert!(within(raised) && within(holes));
}

/// A stream that begins, timed by its own packets on a network that jitters:
/// how far its clock still moves once it is heard.
#[test]
fn a_new_streams_own_clock_is_not_heard_settling() {
    for (network, late_ms) in [("wired", 1), ("a poor network", 30)] {
        let mut said = vec![];
        for as_before in [true, false] {
            let (mut resyncs, mut ppm, mut took) = (0, 0.0f64, 0.0);
            for seed in 0..60 {
                let mut sim = Sim::new(48_000, 480, Card::Quiet, as_before, seed);
                sim.run_ms(400 + seed as usize * 13);
                let reader = sim.sender(1, ChannelSet::ALL, 0.5, true);
                sim.senders[0].late_ns = late_ms * MS;
                let feed = sim.feed(&reader, 0, 0);
                let stats = sim.add(1, feed);
                let mut waited = 0;
                while stats.start() != FeedStart::Began {
                    sim.run(1);
                    waited += 10;
                    assert!(waited < 1_000);
                }
                took += f64::from(waited - 10) / 60.0;
                let before = stats.read().2;
                for _ in 0..200 {
                    sim.run(1);
                    ppm = ppm.max(stats.read().0.abs());
                }
                resyncs += stats.read().2 - before;
            }
            said.push((resyncs, ppm, took));
        }
        println!(
            "{network}: (jumps heard, most ppm, ms to sound) before {:.1?}, now {:.1?}",
            said[0], said[1]
        );
        assert!(said[1].0 <= said[0].0, "{network}");
    }
}

/// A stream timed by its packets that comes back after a silence has a new
/// clock, though its buffer is as old as before: it is listened to.
#[test]
fn a_stream_back_from_a_silence_is_listened_to_again() {
    for (back_ms, listens) in [(50, true), (150, true), (300, false)] {
        let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 3);
        let reader = sim.sender(1, ChannelSet::ALL, 0.5, true);
        sim.run_ms(2_000);
        sim.senders[0].next += 3 * 48_000;
        sim.run_ms(3_000 + back_ms);
        let feed = sim.feed(&reader, 0, 0);
        sim.add(1, feed);
        let from = sim.out.len();
        sim.run_ms(500);
        let took = first_sound(&sim, from, 0.5);
        assert_eq!(took >= 190.0, listens, "{back_ms}: {took}");
        assert!(listens || took == 0.0);
    }
}

/// The buffer's audio counts from the stream's last restart and from the
/// lane's present channel on: nothing of before is heard, and nothing clicks.
#[test]
fn audio_of_before_a_restart_or_of_another_channel_is_never_heard() {
    for block in [32usize, 480, 1_024] {
        for before_ms in [0usize, 1, 5, 40, 150] {
            // The sender restarts, with its frames forgotten or not.
            for forgotten in [true, false] {
                let mut sim = Sim::new(48_000, block, Card::Quiet, false, 3);
                let reader = sim.sender(1, ChannelSet::ALL, -0.7, false);
                sim.run_ms(500);
                let sender = &mut sim.senders[0];
                sender.writer.note_restart();
                if forgotten {
                    sender.writer.reset();
                }
                sender.level = 0.5;
                sim.run_ms(before_ms);
                let feed = sim.feed(&reader, 0, 0);
                sim.add(1, feed);
                let from = sim.out.len();
                sim.run_ms(300);
                first_sound(&sim, from, 0.5);
                assert!(sim.out[from..].iter().all(|s| *s >= 0.0), "the old stream");
            }
            // A channel asked for only now, on a lane that was another's.
            let mut sim = Sim::new(48_000, block, Card::Quiet, false, 3);
            let reader = sim.sender(2, ChannelSet::of([0]), -0.7, false);
            sim.run_ms(500);
            let channels = sim.senders[0].writer.channels();
            channels.set(ChannelSet::of([1])).unwrap();
            sim.senders[0].level = 0.5;
            sim.run_ms(before_ms);
            let feed = sim.feed(&reader, 0, 1);
            sim.add(1, feed);
            let from = sim.out.len();
            sim.run_ms(300);
            first_sound(&sim, from, 0.5);
            assert!(sim.out[from..].iter().all(|s| *s >= 0.0), "the old channel");
        }
    }
}

/// A hole in what the buffer holds is waited out: the feed before it plays
/// on, and the new one does not fade in over silence.
#[test]
fn a_feed_does_not_begin_in_a_hole() {
    for hole_ms in [5usize, 20, 45] {
        let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 3);
        let reader = sim.sender(1, ChannelSet::ALL, 0.5, false);
        sim.run_ms(500);
        // The packets of the last ms never come.
        let now = sim.frame_at(sim.play_ns() - sim.base_ns);
        sim.senders[0].next = now + hole_ms as i64 * 48;
        sim.run_ms(hole_ms);
        let old = sim.sender(1, ChannelSet::ALL, 0.5, false);
        // Another stream, received for long, is what plays.
        sim.senders[1].next -= 24_000;
        let feed = sim.feed(&old, 1, 0);
        sim.add(1, feed);
        sim.run_ms(100);
        let from = sim.out.len();
        let feed = sim.feed(&reader, 0, 0);
        sim.add(2, feed);
        sim.run_ms(300);
        for sample in &sim.out[from..] {
            assert!((sample - 0.5).abs() < 1e-3, "{sample}, {hole_ms}");
        }
    }
}

/// Taken back unheard, a feed leaves its outputs as they were; once it has
/// begun it stays. The mixer says which.
#[test]
fn a_feed_is_taken_back_only_if_nobody_has_heard_it() {
    let mut sim = Sim::new(48_000, 480, Card::Quiet, false, 3);
    let one = sim.sender(1, ChannelSet::ALL, 0.5, false);
    sim.run_ms(500);
    let feed = sim.feed(&one, 0, 0);
    let first = sim.add(1, feed);
    sim.run_ms(100);
    assert_eq!(first.start(), FeedStart::Began);
    for (id, waits, start) in [
        (2, 0, FeedStart::Never),
        (3, 1, FeedStart::Never),
        (4, 20, FeedStart::Began),
    ] {
        // One of a stream that only begins: 40 ms until it can be heard.
        let two = sim.sender(1, ChannelSet::ALL, 0.25, false);
        let feed = sim.feed(&two, id as usize - 1, 0);
        let stats = sim.add(id, feed);
        assert_eq!(stats.start(), FeedStart::Waiting);
        sim.run(waits);
        let take_back = MixerCommand::RemoveUnheard(FeedId(id));
        sim.commands.try_send(take_back).unwrap();
        let from = sim.out.len();
        sim.run(5);
        assert_eq!(stats.start(), start, "{id}");
        let level = if start == FeedStart::Began { 0.25 } else { 0.5 };
        for sample in &sim.out[from..] {
            assert!((sample - level).abs() < 1e-3, "{sample}, {id}");
        }
    }
    // A feed refused has not begun either.
    let feed = sim.feed(&one, 0, 0);
    let refused = sim.add(4, feed);
    sim.run(1);
    assert_eq!(refused.start(), FeedStart::Never);
}

#[path = "mixer_cover.rs"]
mod cover;
