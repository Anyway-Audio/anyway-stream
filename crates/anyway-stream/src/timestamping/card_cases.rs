// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A network card's clock steered beside a whole clock that follows, with the
//! true error known: Syncs that come late one by one and in bursts, as measured
//! on 2026-12-28 between a Raspberry Pi 5 and a satellite clock, a leader whose
//! time jumps, another leader, a sleep.
//!
//! ```text
//! cargo test --release -p anyway-stream --lib card_cases -- --include-ignored --nocapture
//! ```

use super::service::tests::{card, FakeState};
use super::service::{ArrivalTime, Hardware, HardwareStatus};
use crate::clock::ClockModel;
use crate::ordinary_clock::{ClockConfig, OrdinaryClock, Transmit};
use anyway_stream_proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

const S: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;
const EVERY: i64 = S / 8;
const PATH: i64 = 20_000;
const START: i64 = 1_798_440_000 * S;

struct Random(u64);

impl Random {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn between(&mut self, low: f64, high: f64) -> f64 {
        low + self.unit() * (high - low)
    }
    /// What a queue adds, `mean_ns` on average.
    fn queue(&mut self, mean_ns: f64) -> i64 {
        (-(1.0 - self.unit()).ln() * mean_ns) as i64
    }
}

#[derive(Clone, Copy)]
struct Leader {
    last: u8,
    priority1: u8,
    /// Its time less the local time, and how much faster it runs.
    ahead_ns: i64,
    drift: f64,
    serving: bool,
}

impl Leader {
    fn port(&self) -> PortIdentity {
        PortIdentity {
            clock: ClockIdentity([0, 0, 0, 0xff, 0xfe, 0, 0, self.last]),
            port: 1,
        }
    }
    fn time(&self, local: i64) -> i64 {
        START + self.ahead_ns + local + (local as f64 * self.drift) as i64
    }
    fn message(&self, kind: u8, sequence: u16, message: &Message) -> Vec<u8> {
        let header = Header {
            message_type: kind,
            domain: 0,
            flags: if kind == ptp::SYNC {
                ptp::FLAG_TWO_STEP
            } else {
                0
            },
            correction: 0,
            source: self.port(),
            sequence_id: sequence,
            log_interval: if kind == ptp::SYNC || kind == ptp::FOLLOW_UP {
                -3
            } else {
                0
            },
        };
        ptp::write(&header, message).unwrap()
    }
}

struct Bench {
    clock: OrdinaryClock,
    hardware: Hardware,
    card: Arc<Mutex<FakeState>>,
    leaders: Vec<Leader>,
    random: Random,
    noise_ns: f64,
    tick: i64,
    /// The clock held to the leader, by either word, while it was so far off, ns.
    worst_locked: i64,
    worst_held: i64,
    /// Since when the leader's time has been what it is, for those two.
    moved_at: i64,
    /// The card's true error now, and the looks that found it locked and held.
    error_ns: i64,
    looks: [u32; 3],
}

impl Bench {
    /// The card measured: 61 ppm off by itself, its rate in steps, readings
    /// that take 1 us.
    fn new(seed: u64, rate: f64, noise_ns: f64) -> Bench {
        let (hardware, state) = card(START as f64 + 1e7, rate, true);
        {
            let mut state = state.lock().unwrap();
            state.rate_step_ppb = 15.0;
            state.reading_ns = 1_000;
        }
        let us = PortIdentity {
            clock: ClockIdentity([0, 0, 0, 0xff, 0xfe, 0, 0, 99]),
            port: 1,
        };
        Bench {
            clock: OrdinaryClock::new(ClockConfig::follow_only(0, us), ClockModel::fixed(0, 0)),
            hardware,
            card: state,
            leaders: vec![Leader {
                last: 1,
                priority1: 128,
                ahead_ns: 0,
                drift: -7.8e-6,
                serving: true,
            }],
            random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            noise_ns,
            tick: 0,
            worst_locked: 0,
            worst_held: 0,
            moved_at: 0,
            error_ns: 0,
            looks: [0; 3],
        }
    }

    fn now(&self) -> i64 {
        self.tick * EVERY
    }

    fn status(&self) -> HardwareStatus {
        self.hardware.status_at(self.now())
    }

    fn followed(&self) -> Option<Leader> {
        let grandmaster = self.clock.status().grandmaster()?;
        self.leaders
            .iter()
            .copied()
            .find(|leader| leader.port().clock == grandmaster)
    }

    /// The card against the leader followed, at local time `at`.
    fn look(&mut self, at: i64) {
        let Some(leader) = self.followed() else {
            return;
        };
        self.error_ns = self.card.lock().unwrap().phc(at) - leader.time(at);
        let status = self.hardware.status_at(at);
        self.looks[0] += 1;
        self.looks[1] += u32::from(status.servo_locked);
        self.looks[2] += u32::from(status.held);
        if at - self.moved_at > 2 * S {
            let off = self.error_ns.abs();
            if status.servo_locked {
                self.worst_locked = self.worst_locked.max(off);
            }
            if status.held {
                self.worst_held = self.worst_held.max(off);
            }
        }
    }

    fn hear(&mut self, message: &[u8], at: i64) {
        self.clock.handle_message(message, at);
        if self.clock.clock().is_none() {
            self.hardware.no_time();
        }
        if let Some(measurement) = self.clock.take_sync_measurement() {
            self.hardware.measured(measurement);
        }
    }

    fn answer(&mut self, out: Vec<Transmit>, at: i64) {
        for transmit in out {
            let Some(report) = transmit.report else {
                continue;
            };
            let (request, _) = ptp::parse(&transmit.bytes).unwrap();
            self.clock.sent(report, at);
            let received = at + PATH + self.random.queue(self.noise_ns);
            for leader in self.leaders.clone() {
                if leader.serving && self.followed().is_some_and(|it| it.last == leader.last) {
                    let answer = Message::DelayResp {
                        receive_ns: leader.time(received),
                        requesting: request.source,
                    };
                    let answer = leader.message(ptp::DELAY_RESP, request.sequence_id, &answer);
                    self.hear(&answer, received + PATH);
                }
            }
        }
    }

    /// One Sync interval, whose Sync comes `late_ns` later than it should.
    fn sync(&mut self, late_ns: i64) {
        self.tick += 1;
        let sent = self.now();
        for leader in self.leaders.clone() {
            if !leader.serving {
                continue;
            }
            let sequence = self.tick as u16;
            if self.tick % 8 == 0 {
                let announce = Message::Announce(Announce {
                    origin_ns: 0,
                    utc_offset: 37,
                    priority1: leader.priority1,
                    clock_class: 6,
                    clock_accuracy: 0xfe,
                    variance: 0xffff,
                    priority2: 128,
                    grandmaster: leader.port().clock,
                    steps_removed: 0,
                    time_source: 0x20,
                });
                let sequence = (self.tick / 8) as u16;
                let announce = leader.message(ptp::ANNOUNCE, sequence, &announce);
                self.hear(&announce, sent + PATH);
            }
            let at = sent + PATH + self.random.queue(self.noise_ns) + late_ns;
            let sync = leader.message(ptp::SYNC, sequence, &Message::Sync { origin_ns: 0 });
            let stamp = {
                let mut card = self.card.lock().unwrap();
                card.now_local = at + 30_000;
                card.phc(at)
            };
            let from = Some(Ipv4Addr::new(192, 0, 2, 99));
            let arrival =
                self.hardware
                    .arrival_time(&sync, Some(stamp), at + 20_000, from, false, || true);
            if let ArrivalTime::At(local) = arrival {
                self.hear(&sync, local);
                let origin = Message::FollowUp {
                    precise_origin_ns: leader.time(sent),
                };
                let follow_up = leader.message(ptp::FOLLOW_UP, sequence, &origin);
                self.hear(&follow_up, local + 50_000);
            }
        }
        for part in 1..=4 {
            let at = sent + 20 * MS + part * 25 * MS;
            self.card.lock().unwrap().now_local = at;
            let out = self.clock.poll(at);
            self.answer(out, at);
            self.hardware.refresh(at);
            self.look(at);
        }
    }

    fn run(&mut self, seconds: i64) {
        for _ in 0..seconds * 8 {
            self.sync(0);
        }
    }

    /// The largest true error of the card over Syncs as late as these, ms.
    fn worst_over(&mut self, late_ms: &[f64]) -> i64 {
        let mut worst = 0;
        for late in late_ms {
            self.sync((late * 1e6) as i64);
            worst = worst.max(self.error_ns.abs());
        }
        worst
    }

    fn truthful(&self, what: &str) {
        assert!(
            // The time followed itself may be off by as much after a long burst.
            self.worst_locked < 50_000,
            "{what}: locked {} ns off",
            self.worst_locked
        );
        assert!(
            self.worst_held < 100_000,
            "{what}: held {} ns off",
            self.worst_held
        );
    }
}

/// How late the Syncs of the runs of 2026-12-28 came, ms, one after another: by
/// the second judge's record, less the steps the card was given meanwhile.
const RECORDED: [&[f64]; 8] = [
    &[5.13],
    &[5.42],
    &[9.02, 0.0, 7.12, 8.16],
    &[1.69, 0.0, 2.5, 0.0, 0.0, 0.0, 0.36, 0.9, 1.62, 0.0, 12.68],
    &[12.25, 12.25, 12.24, 12.23, 12.23, 12.24, 12.21],
    &[
        10.71, 10.71, 10.69, 10.69, 10.69, 10.68, 10.68, 10.66, 10.66, 10.66, 10.65, 10.65,
    ],
    &[1.23, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 8.04],
    &[0.66, 0.41, 0.7, 0.38, 0.62, 0.48, 0.33],
];

#[test]
fn late_syncs_as_recorded_do_not_move_the_card() {
    for seed in 1..=4 {
        let mut bench = Bench::new(seed, -61e-6, 8_000.0);
        bench.run(60);
        assert_eq!(bench.status().steps, 1, "at the start");
        for (n, late) in RECORDED.iter().enumerate() {
            let mut worst = bench.worst_over(late);
            worst = worst.max(bench.worst_over(&[0.0; 160]));
            let steps = bench.status().steps;
            assert_eq!(steps, 1, "seed {seed}, burst {n}: a step");
            assert!(worst < 40_000, "seed {seed}, burst {n}: {worst} ns");
        }
        bench.truthful("recorded");
    }
}

#[test]
fn a_burst_of_16_s_leaves_the_card_at_its_last_good_rate() {
    for seed in 1..=8 {
        let mut bench = Bench::new(seed, -61e-6, 8_000.0);
        bench.run(60);
        let late: Vec<f64> = (0..128).map(|_| bench.random.between(1.0, 13.0)).collect();
        let worst = bench.worst_over(&late).max(bench.worst_over(&[0.0; 320]));
        assert_eq!(bench.status().steps, 1, "seed {seed}");
        assert!(worst < 60_000, "seed {seed}: {worst} ns");
        bench.truthful("16 s");
        bench.run(20);
        assert!(bench.status().held, "{:?}", bench.status());
    }
}

/// On the path measured (single Syncs scatter by 9 us) and on a quiet one.
#[test]
fn the_card_counts_as_locked_when_it_is() {
    for (seed, noise) in [
        (1, 8_000.0),
        (2, 8_000.0),
        (3, 8_000.0),
        (4, 800.0),
        (5, 50.0),
    ] {
        let mut bench = Bench::new(seed, -61e-6, noise);
        bench.run(30);
        bench.looks = [0; 3];
        let mut worst = 0;
        for _ in 0..300 * 8 {
            bench.sync(0);
            worst = worst.max(bench.error_ns.abs());
        }
        let [all, locked, held] = bench.looks;
        println!("noise {noise}: locked {locked} held {held} of {all}, worst {worst} ns");
        assert!(
            locked * 100 >= all * 95,
            "noise {noise}: locked {locked} of {all}"
        );
        assert!(
            held * 100 >= all * 95,
            "noise {noise}: held {held} of {all}"
        );
        bench.truthful("steady");
    }
}

#[test]
fn a_leader_that_jumps_is_followed_once() {
    for (seed, by) in [
        (1, 5 * MS),
        (2, -5 * MS),
        (3, 60 * MS),
        (4, -3 * S),
        (5, 2 * MS),
    ] {
        let mut bench = Bench::new(seed, -61e-6, 8_000.0);
        bench.run(60);
        bench.leaders[0].ahead_ns += by;
        bench.moved_at = bench.now();
        bench.run(60);
        let status = bench.status();
        assert_eq!(status.steps, 2, "{by}: {status:?}");
        assert!(bench.error_ns.abs() < 30_000, "{by}: {}", bench.error_ns);
        assert!(status.held && status.servo_locked, "{by}: {status:?}");
        bench.truthful("jump");
    }
}

/// Close to the one before, it is come to by rate; far from it, by one step.
#[test]
fn another_leader_is_come_to_as_the_time_given_comes_to_it() {
    for (seed, ahead, steps) in [(1, 400_000, 1), (2, -900_000, 1), (3, 9 * S, 2)] {
        let mut bench = Bench::new(seed, -61e-6, 8_000.0);
        bench.run(60);
        let other = Leader {
            last: 2,
            priority1: 100,
            ahead_ns: ahead,
            drift: 9e-6,
            serving: true,
        };
        // Its time where the first one's is now, and `ahead` on.
        let now = bench.now();
        let apart = bench.leaders[0].time(now) - other.time(now);
        bench.leaders.push(Leader {
            ahead_ns: ahead + apart + ahead,
            ..other
        });
        for _ in 0..60 * 8 {
            let before = bench.followed().map(|leader| leader.last);
            bench.sync(0);
            if bench.followed().map(|leader| leader.last) != before {
                bench.moved_at = bench.now();
            }
        }
        let status = bench.status();
        assert_eq!(status.steps, steps, "{ahead}: {status:?}");
        assert!(bench.error_ns.abs() < 30_000, "{ahead}: {}", bench.error_ns);
        assert!(status.held && status.servo_locked, "{ahead}: {status:?}");
        bench.truthful("another leader");
    }
}

/// The local clock stands still in a sleep; the card's may go on or not.
#[test]
fn after_a_sleep_the_card_is_set_once() {
    for (seed, card_ran) in [(1, true), (2, false)] {
        let mut bench = Bench::new(seed, -61e-6, 8_000.0);
        bench.run(60);
        let slept = 100 * S;
        bench.leaders[0].ahead_ns += slept;
        if card_ran {
            bench.card.lock().unwrap().offset_ns += slept as f64 * (1.0 + 30e-6);
        }
        bench.clock.resumed(bench.now(), slept);
        bench.moved_at = bench.now();
        bench.run(60);
        let status = bench.status();
        assert!(status.steps <= 2, "{status:?}");
        assert!(bench.error_ns.abs() < 30_000, "{}", bench.error_ns);
        assert!(status.held && status.servo_locked, "{status:?}");
        bench.truthful("sleep");
    }
}

fn random_run(seed: u64) {
    let mut random = Random(seed.wrapping_mul(0xd134_2543_de82_ef95) | 1);
    let noise = random.between(100.0, 10_000.0);
    let mut bench = Bench::new(seed, random.between(-100e-6, 100e-6), noise);
    bench.run(40);
    let mut steps = 1;
    for _ in 0..6 {
        match (random.unit() * 4.0) as u32 {
            0 => {
                let by = random.between(2.0, 200.0) * if random.unit() < 0.5 { -1.0 } else { 1.0 };
                bench.leaders[0].ahead_ns += (by * 1e6) as i64;
                bench.moved_at = bench.now();
                steps += 1;
                bench.run(60);
            }
            _ => {
                let long = random.between(0.1, 16.0);
                let share = random.between(0.1, 1.0);
                for _ in 0..(long * 8.0).ceil() as i64 {
                    let late = match random.unit() < share {
                        true => random.between(1e6, 13e6) as i64,
                        false => 0,
                    };
                    let error = bench.worst_over(&[late as f64 / 1e6]);
                    assert!(error < 80_000, "seed {seed}: {error} ns in a burst");
                }
                bench.run(60);
            }
        }
        let status = bench.status();
        assert_eq!(status.steps, steps, "seed {seed}: {status:?}");
        assert!(
            bench.error_ns.abs() < 50_000,
            "seed {seed}: {} ns",
            bench.error_ns
        );
        assert!(
            status.held && status.servo_locked,
            "seed {seed}: {status:?}"
        );
        bench.truthful(&format!("seed {seed}"));
    }
}

#[test]
fn random_runs() {
    (1..=20).for_each(random_run);
}

#[test]
#[ignore = "long: run it with --release"]
fn many_random_runs() {
    let mut bad = 0;
    for seed in 1..=2_000 {
        bad += u32::from(std::panic::catch_unwind(|| random_run(seed)).is_err());
    }
    assert_eq!(bad, 0);
}
