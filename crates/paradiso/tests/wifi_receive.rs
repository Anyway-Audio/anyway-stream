// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The whole receive path under simulated Wi-Fi: a sender, a path that
//! delays, bunches and loses packets, the receiver, the clock recovered
//! from the stream, and playout to a sound card with its own rate. No
//! sockets and no sound card, so the timing is exact and repeatable.

use paradiso::clock::MediaClock;
use paradiso::playout::{LinkOffset, OffsetStep, Playout};
use paradiso::proto::pcm::Encoding;
use paradiso::receiver::{Receiver, ReceiverConfig};
use paradiso::resample::TAPS;
use paradiso::ring::RingReader;
use paradiso::sender::Packetizer;
use paradiso::stream_clock::StreamClock;

const RATE: u32 = 48_000;
const PACKET: u64 = 48;
const BLOCK: usize = 480;
/// The sender's clock against local time, and the sound card's.
const SENDER_PPM: f64 = 40.0;
const CARD_PPM: f64 = -25.0;
/// How long after its callback a block plays.
const AHEAD_NS: i64 = 5_000_000;
/// What a receiver on Wi-Fi allows for the network (60 ms).
const ALLOWANCE: u32 = 2880;
/// The stream's first timestamp: it wraps about 20 s in.
const FIRST: u32 = u32::MAX - 1_000_000;
const LEVEL: f32 = 0.1;
const SECOND: i64 = 1_000_000_000;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What goes wrong, each as (from, to) in local time.
#[derive(Default)]
struct Trouble {
    /// One packet in a hundred is lost.
    loss: Option<(i64, i64)>,
    /// The sender is silent.
    pause: Option<(i64, i64)>,
    /// From a local time on, timestamps are this many frames further on.
    step: Option<(i64, i32)>,
    /// Packets are held and delivered together this often, as an access
    /// point does with multicast when a client is saving power.
    bunch: Option<i64>,
}

/// What was seen of the output over a stretch of time.
struct Seen {
    /// The largest change from one output sample to the next.
    step: f32,
    /// Smallest and largest delay from the sender to the card, in frames.
    delay: (f64, f64),
    /// Largest rate correction, in parts per million.
    correction: f64,
    /// Blocks played that held no sound.
    silent_blocks: u32,
}

impl Seen {
    fn new() -> Self {
        Seen {
            step: 0.0,
            delay: (f64::MAX, f64::MIN),
            correction: 0.0,
            silent_blocks: 0,
        }
    }
}

struct Bench {
    trouble: Trouble,
    rng: Lcg,
    packetizer: Packetizer,
    next_packet: u64,
    /// The next packet to arrive, and when.
    pending: Option<(i64, u64)>,
    last_arrival: i64,
    losing: bool,
    /// Runs of packets lost in a row.
    lost_runs: u64,
    receiver: Receiver,
    reader: RingReader,
    clock: StreamClock,
    playout: Playout,
    offset: LinkOffset,
    media: MediaClock,
    last_newest: Option<u32>,
    block: u64,
    out: Vec<f32>,
    last_sample: f32,
    seen: Seen,
    /// Whether the last block played held sound.
    sounding: bool,
}

impl Bench {
    fn new(trouble: Trouble) -> Self {
        let receiver = Receiver::new(ReceiverConfig {
            payload_type: 97,
            encoding: Encoding::L24,
            channels: 1,
            sample_rate: RATE,
            capacity_frames: 48_000,
        });
        Bench {
            trouble,
            rng: Lcg(11),
            packetizer: Packetizer::new(97, Encoding::L24, 1, 0x5157, 9),
            next_packet: 0,
            pending: None,
            last_arrival: i64::MIN,
            losing: false,
            lost_runs: 0,
            reader: receiver.reader(),
            receiver,
            clock: StreamClock::new(RATE, false),
            playout: Playout::new(1, RATE, RATE),
            offset: LinkOffset::told(RATE, ALLOWANCE),
            media: MediaClock {
                sample_rate: RATE,
                offset: 0,
            },
            last_newest: None,
            block: 0,
            out: vec![0.0; BLOCK],
            last_sample: 0.0,
            seen: Seen::new(),
            sounding: false,
        }
    }

    fn sent_ns(packet: u64) -> i64 {
        (packet as f64 * 1e6 / (1.0 + SENDER_PPM * 1e-6)).round() as i64
    }

    /// The sender's stream position at a local time, in frames.
    fn sender_frame(local_ns: i64) -> f64 {
        FIRST as f64 + local_ns as f64 * (1.0 + SENDER_PPM * 1e-6) * RATE as f64 / 1e9
    }

    fn callback_ns(block: u64) -> i64 {
        (block as f64 * 1e7 / (1.0 + CARD_PPM * 1e-6)).round() as i64
    }

    /// When a packet arrives, if it does. The path takes 2 ms at best;
    /// most packets take up to 1.25 ms more and one in five up to 10 ms
    /// more, each behind the one before; and every 7 s everything sent in
    /// 30 ms is delivered at once.
    fn arrival(&mut self, packet: u64) -> Option<i64> {
        let sent = Self::sent_ns(packet);
        let within = |span: Option<(i64, i64)>| span.is_some_and(|(a, b)| (a..b).contains(&sent));
        let wide = self.rng.next() < 0.2;
        let jitter = self.rng.next() * if wide { 10e6 } else { 1.25e6 };
        let lost = self.rng.next() < 0.01;
        if within(self.trouble.pause) {
            return None;
        }
        if lost && within(self.trouble.loss) {
            if !self.losing {
                self.lost_runs += 1;
            }
            self.losing = true;
            return None;
        }
        self.losing = false;
        let held = sent >= 7 * SECOND && sent % (7 * SECOND) < 30_000_000;
        let arrival = if let Some(every) = self.trouble.bunch {
            ((sent + 2_000_000) / every + 1) * every
        } else if held {
            sent - sent % (7 * SECOND) + 32_000_000
        } else {
            sent + 2_000_000 + jitter as i64
        };
        let arrival = arrival.max(self.last_arrival);
        self.last_arrival = arrival;
        Some(arrival)
    }

    /// Runs until local time until_ns, as the receive thread and the
    /// sound card's callback would, and returns what was seen.
    fn run(&mut self, until_ns: i64) -> Seen {
        self.seen = Seen::new();
        let mut payload = [0.0f32; PACKET as usize];
        let mut bytes = Vec::new();
        loop {
            let now = Self::callback_ns(self.block);
            if now >= until_ns {
                return std::mem::replace(&mut self.seen, Seen::new());
            }
            // Everything that has arrived by this callback.
            loop {
                while self.pending.is_none() && Self::sent_ns(self.next_packet) < now {
                    let packet = self.next_packet;
                    self.next_packet += 1;
                    self.pending = self.arrival(packet).map(|arrival| (arrival, packet));
                }
                let Some((arrival, packet)) = self.pending.filter(|(arrival, _)| *arrival <= now)
                else {
                    break;
                };
                self.pending = None;
                let first = packet * PACKET;
                for (index, sample) in payload.iter_mut().enumerate() {
                    let phase = ((first + index as u64) % 48) as f32 / 48.0;
                    // A cosine: every packet starts at a peak, so a cut
                    // at a packet's edge is as large as a cut can be.
                    *sample = LEVEL * (phase * std::f32::consts::TAU).cos();
                }
                let stepped = match self.trouble.step {
                    Some((from, frames)) if Self::sent_ns(packet) >= from => frames as u32,
                    _ => 0,
                };
                let timestamp = FIRST.wrapping_add(first as u32).wrapping_add(stepped);
                self.packetizer.packet(timestamp, &payload, &mut bytes);
                if let Ok(Some(timestamp)) = self.receiver.push(&bytes, arrival, None) {
                    self.clock.packet(arrival, timestamp);
                }
            }
            self.callback(now);
            self.block += 1;
        }
    }

    /// One block, as the sound card's callback plays it.
    fn callback(&mut self, now: i64) {
        self.out.fill(0.0);
        self.sounding = false;
        let Some(model) = self.clock.model() else {
            return;
        };
        let block = BLOCK as u32;
        let delay = (AHEAD_NS * RATE as i64 / SECOND) as u32;
        let card = delay + block + (TAPS / 2) as u32;
        match self.offset.before_block(card, block) {
            OffsetStep::Settling => return,
            OffsetStep::Play { raised } => {
                if raised {
                    self.playout.restart();
                }
            }
        }
        let late = (self.clock.lateness_ns() * RATE as i64 / SECOND) as u32;
        if self.offset.cover_network(late) {
            self.playout.restart();
        }
        let (frame, fraction) = self.media.position(model.ptp_ns(now + AHEAD_NS));
        let target = (
            self.media
                .timestamp(frame)
                .wrapping_sub(self.offset.frames()),
            fraction,
        );
        self.playout.render(&mut self.reader, target, &mut self.out);
        if let (Some(newest), Some((next, part))) = (self.reader.head(), self.playout.position()) {
            let needed = next.wrapping_add((TAPS / 2) as u32);
            let margin = newest.wrapping_sub(needed) as i32;
            let arrived = newest.wrapping_sub(self.last_newest.unwrap_or(newest));
            self.last_newest = Some(newest);
            if self.offset.after_block(margin, arrived, block) {
                self.playout.restart();
            }
            // Where the sender is when the next block starts playing,
            // against what will be playing then.
            let sender = Self::sender_frame(Self::callback_ns(self.block + 1) + AHEAD_NS);
            let whole = (sender.floor() as u64 as u32).wrapping_sub(next) as i32;
            let behind = whole as f64 + sender.fract() - part;
            self.seen.delay = (self.seen.delay.0.min(behind), self.seen.delay.1.max(behind));
        }
        let correction = self.playout.stats().correction_ppm.abs();
        self.seen.correction = self.seen.correction.max(correction);
        for sample in &self.out {
            self.seen.step = self.seen.step.max((sample - self.last_sample).abs());
            self.last_sample = *sample;
        }
        self.sounding = self.out.iter().any(|sample| sample.abs() > LEVEL / 2.0);
        if !self.sounding {
            self.seen.silent_blocks += 1;
        }
    }
}

/// The largest step a 1 kHz tone at LEVEL makes on its own is 0.013; a
/// cut to or from silence makes up to 0.1.
const SMOOTH: f32 = 0.02;

/// Plays for this long with nothing wrong but the path, and checks that
/// after the first ten seconds nothing moves.
fn plays_steadily(seconds: i64) {
    let mut bench = Bench::new(Trouble::default());
    bench.run(10 * SECOND);
    let resyncs = bench.playout.stats().resyncs;
    let seen = bench.run(seconds * SECOND);
    assert_eq!(bench.playout.stats().resyncs, resyncs);
    assert_eq!(bench.offset.raises(), 0);
    assert_eq!(bench.clock.restarts(), 0);
    let moved_ms = (seen.delay.1 - seen.delay.0) / 48.0;
    // 0.03 to 0.04 ms as built; without the rate recovered, 0.46 ms.
    assert!(moved_ms < 0.1, "the delay moved {moved_ms} ms");
    assert!(seen.correction < 150.0, "corrected {} ppm", seen.correction);
    assert!(seen.step < SMOOTH, "a step of {}", seen.step);
    assert_eq!(bench.playout.stats().gaps, 0);
}

#[test]
fn simulated_wifi_plays_steadily() {
    plays_steadily(30);
}

/// The same for five minutes: about a minute to run unoptimised.
#[test]
#[ignore]
fn five_minutes_of_simulated_wifi_plays_steadily() {
    plays_steadily(300);
}

#[test]
fn lost_packets_become_counted_faded_gaps() {
    let mut bench = Bench::new(Trouble {
        loss: Some((10 * SECOND, 38 * SECOND)),
        ..Trouble::default()
    });
    bench.run(10 * SECOND);
    let seen = bench.run(40 * SECOND);
    assert!(bench.lost_runs > 200, "only {} runs lost", bench.lost_runs);
    assert_eq!(bench.playout.stats().gaps, bench.lost_runs);
    assert!(seen.step < SMOOTH, "a step of {}", seen.step);
    assert_eq!(bench.offset.raises(), 0);
}

#[test]
fn packets_delivered_in_bunches_play_without_gaps() {
    // Every beacon of an access point: 102.4 ms, more than is allowed for
    // the network to begin with.
    let mut bench = Bench::new(Trouble {
        bunch: Some(102_400_000),
        ..Trouble::default()
    });
    bench.run(20 * SECOND);
    let (raises, resyncs) = (bench.offset.raises(), bench.playout.stats().resyncs);
    assert!(
        raises > 0,
        "the delay was never raised to cover the bunches"
    );
    let seen = bench.run(40 * SECOND);
    assert_eq!(seen.silent_blocks, 0);
    assert!(seen.step < SMOOTH, "a step of {}", seen.step);
    assert_eq!(bench.offset.raises(), raises);
    assert_eq!(bench.playout.stats().resyncs, resyncs);
    let moved_ms = (seen.delay.1 - seen.delay.0) / 48.0;
    assert!(moved_ms < 0.3, "the delay moved {moved_ms} ms");
}

#[test]
fn a_timestamp_step_of_half_a_second_is_played_through() {
    // The sender's timestamps fall back 500 ms mid-stream.
    let mut bench = Bench::new(Trouble {
        step: Some((20 * SECOND, -24_000)),
        ..Trouble::default()
    });
    bench.run(30 * SECOND);
    assert_eq!(bench.clock.restarts(), 1);
    assert_eq!(bench.offset.raises(), 0);
    let seen = bench.run(40 * SECOND);
    assert_eq!(seen.silent_blocks, 0);
    assert_eq!(bench.offset.raises(), 0);
}

#[test]
fn a_sender_pause_and_resume_recovers_without_raising_the_delay() {
    let mut bench = Bench::new(Trouble {
        pause: Some((20 * SECOND, 30 * SECOND)),
        ..Trouble::default()
    });
    bench.run(29 * SECOND);
    assert!(
        !bench.sounding,
        "still sounding nine seconds into the pause"
    );
    bench.run(33 * SECOND);
    assert!(
        bench.sounding,
        "not playing three seconds after the sender came back"
    );
    assert_eq!(bench.clock.restarts(), 1);
    // Once settled again, it stays put.
    bench.run(40 * SECOND);
    let resyncs = bench.playout.stats().resyncs;
    let seen = bench.run(50 * SECOND);
    assert_eq!(bench.playout.stats().resyncs, resyncs);
    assert_eq!(bench.offset.raises(), 0);
    let moved_ms = (seen.delay.1 - seen.delay.0) / 48.0;
    assert!(moved_ms < 0.1, "the delay moved {moved_ms} ms");
}
