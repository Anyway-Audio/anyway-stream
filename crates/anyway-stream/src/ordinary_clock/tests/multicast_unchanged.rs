// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The clock that uses the PTP groups does the same, message for message,
//! as it did before clocks by address were added: seeded networks of
//! clocks, with loss, reordering, noise, stops and starts, a step, a
//! sleep and strangers' messages, each run hashed (every message sent, to
//! where, when, and the clock's state each 100 ms). The hashes were taken
//! from the code before that change (anyway-stream 4791fe4c).
//!
//! A hash that changes means that the clock's decisions or its messages
//! changed. When that is meant, take the new ones from the failure; it is
//! never to come of work on clocks by address.

use super::*;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

/// FNV-1a, 64 bits.
struct Hash(u64);

impl Hash {
    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn number(&mut self, n: i64) {
        self.bytes(&n.to_be_bytes());
    }
}

struct Segment {
    clocks: Vec<OrdinaryClock>,
    running: Vec<bool>,
    /// On the way: when it arrives, a tie-breaker, to whom, from whom.
    way: std::collections::BTreeMap<(i64, u64), (usize, usize, Vec<u8>)>,
    count: u64,
    rng: Rng,
    hash: Hash,
    sent: u64,
}

impl Segment {
    fn send(&mut self, from: usize, transmits: Vec<Transmit>, now: i64) {
        let mut pending = transmits;
        while !pending.is_empty() {
            let mut next = Vec::new();
            for transmit in pending {
                self.sent += 1;
                assert_eq!(transmit.to, None, "to the groups only");
                self.hash.number(now);
                self.hash.bytes(&[
                    from as u8,
                    u8::from(transmit.port == Port::Event),
                    u8::from(transmit.group == Group::Primary),
                ]);
                self.hash.bytes(&transmit.bytes);
                if let Some(report) = transmit.report {
                    let left = now + 2_000 + self.rng.below(3_000) as i64;
                    next.extend(self.clocks[from].sent(report, left));
                }
                for to in 0..self.clocks.len() {
                    let copies = 1 + u64::from(self.rng.one_in(200));
                    for _ in 0..copies {
                        if self.rng.one_in(50) {
                            continue;
                        }
                        // Up to 60 us of noise; now and then 5 ms late, so
                        // that messages change places.
                        let late = self.rng.below(60_000)
                            + if self.rng.one_in(100) { 5_000_000 } else { 0 };
                        self.count += 1;
                        self.way.insert(
                            (now + 80_000 + late as i64, self.count),
                            (to, from, transmit.bytes.clone()),
                        );
                    }
                }
            }
            pending = next;
        }
    }

    /// A message no clock of the segment sent.
    fn stranger(&mut self, now: i64) {
        let len = 34 + self.rng.below(60) as usize;
        let mut bytes: Vec<u8> = (0..len).map(|_| self.rng.next() as u8).collect();
        // Most often a well formed header, Signaling and management
        // messages among them.
        if !self.rng.one_in(8) {
            bytes[0] &= 0x0f;
            bytes[1] = 2;
            bytes[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            bytes[4] = 0;
        }
        let to = self.rng.below(self.clocks.len() as u64) as usize;
        self.count += 1;
        self.way
            .insert((now + 50_000, self.count), (to, usize::MAX, bytes));
    }

    fn state(&mut self, now: i64) {
        for clock in &self.clocks {
            let status = clock.status();
            self.hash.bytes(&[
                match status.role {
                    Role::Listening => 0,
                    Role::Master => 1,
                    Role::Follower => 2,
                },
                u8::from(status.locked()),
            ]);
            self.hash
                .bytes(&status.grandmaster().map_or([0; 8], |id| id.0));
            self.hash.number(status.generation as i64);
            self.hash
                .number(clock.clock().map_or(0, |model| model.ptp_ns(now)));
        }
    }
}

fn run(clocks: Vec<OrdinaryClock>, seed: u64) -> (u64, u64) {
    let mut segment = Segment {
        running: vec![true; clocks.len()],
        clocks,
        way: Default::default(),
        count: 0,
        rng: Rng(seed | 1),
        hash: Hash(0xcbf2_9ce4_8422_2325),
        sent: 0,
    };
    let mut now = 0;
    while now < 150_000_000_000 {
        while segment
            .way
            .first_key_value()
            .is_some_and(|((at, _), _)| *at <= now)
        {
            let ((at, _), (to, from, bytes)) = segment.way.pop_first().unwrap();
            if !segment.running[to] {
                continue;
            }
            let source = (from != usize::MAX).then(|| Ipv4Addr::new(192, 0, 2, 1 + from as u8));
            let replies = segment.clocks[to].handle_message_from(&bytes, at, source);
            segment.send(to, replies, at);
        }
        for index in 0..segment.clocks.len() {
            if segment.running[index] {
                let due = segment.clocks[index].poll(now);
                segment.send(index, due, now);
            }
        }
        if segment.rng.one_in(200) {
            segment.stranger(now);
        }
        // A clock stops, and comes back after 10 s on average.
        if segment.rng.one_in(5_000) {
            let index = segment.rng.below(segment.clocks.len() as u64) as usize;
            segment.running[index] = false;
        }
        for index in 0..segment.clocks.len() {
            if !segment.running[index] && segment.rng.one_in(2_000) {
                segment.running[index] = true;
            }
        }
        if segment.rng.one_in(15_000) {
            let index = segment.rng.below(segment.clocks.len() as u64) as usize;
            segment.clocks[index].resumed(now, 3_000_000_000);
        }
        if now % 100_000_000 == 0 {
            segment.state(now);
        }
        now += TICK_NS;
    }
    (segment.hash.0, segment.sent)
}

fn networks() -> Vec<(&'static str, Vec<OrdinaryClock>)> {
    let started = |config: ClockConfig, epoch_s: i64| {
        OrdinaryClock::new(config, ClockModel::fixed(0, epoch_s * 1_000_000_000))
    };
    let by_quality = |last| ClockConfig::by_quality(0, identity(last), true);
    vec![
        (
            "a leader and two followers",
            vec![
                started(config(1, true, 100), 1_000),
                started(config(2, false, 0), 0),
                started(config(3, false, 0), 0),
            ],
        ),
        (
            "three that may lead by quality",
            vec![
                started(by_quality(1), 1_000),
                started(by_quality(2), 2_000),
                started(ClockConfig::last_resort(0, identity(3), true), 3_000),
            ],
        ),
        (
            "the standard election under Annex A",
            [(1, 128), (2, 120), (3, 128)]
                .map(|(last, priority1)| {
                    let config = ClockConfig {
                        election: Election::STANDARD,
                        profile: PtpProfile::Aes67Defaults,
                        ..config(last, true, priority1)
                    };
                    started(config, 1_000 * i64::from(last))
                })
                .into(),
        ),
        (
            "the peer delay mechanism",
            [(1, true), (2, true), (3, false)]
                .map(|(last, capable)| {
                    let config = ClockConfig {
                        delay_mechanism: Some(DelayMechanism::P2P),
                        ..config(last, capable, 128)
                    };
                    started(config, 1_000 * i64::from(last))
                })
                .into(),
        ),
        (
            "a follower under ST 2059-2 beside one under IEEE 1588",
            vec![
                started(config(1, true, 100), 1_000),
                started(
                    ClockConfig {
                        profile: PtpProfile::St2059_2,
                        ..config(2, false, 0)
                    },
                    0,
                ),
                started(
                    ClockConfig {
                        profile: PtpProfile::Ieee1588E2E,
                        ptp_minor_version: 0,
                        ..config(3, true, 128)
                    },
                    5_000,
                ),
            ],
        ),
    ]
}

/// The clock works in `f64`, whose last bits another processor's
/// instructions may round otherwise: compared where the hashes were taken.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn a_clock_on_the_groups_sends_and_decides_as_before() {
    /// For each network and seed, the hash and how many messages were sent.
    const BEFORE: &[(u64, u64)] = &[
        (0x6f37f254c58a1164, 2997),
        (0xc5699e81ba9efeed, 1461),
        (0x0c96020e5d875309, 2395),
        (0xe42c40513742c477, 2869),
        (0x443577c67338ac5a, 2389),
        (0x4d82d8fd83e43fdf, 2876),
        (0x5a0706ce0c7d499f, 2947),
        (0x2d0f963fdda3d313, 2988),
        (0x864a4fb3e3b17654, 3019),
        (0xeeba27a5c7a3045c, 4210),
        (0xd09485d509f9e6a2, 4484),
        (0x1d63d8d2976d9698, 4299),
        (0x9662313e3bfbc743, 2762),
        (0xb8af1279bbecaee3, 2369),
        (0x9e4578d546148cd2, 2753),
    ];
    let mut now = Vec::new();
    for (name, _) in networks() {
        for seed in [0x1234_5678_9abc_def1, 0x0bad_cafe_0000_0101, 0x7777_1111] {
            let clocks = networks()
                .into_iter()
                .find(|(other, _)| *other == name)
                .unwrap()
                .1;
            let (hash, sent) = run(clocks, seed);
            assert!(sent > 1_000, "{name}: only {sent} messages");
            now.push((hash, sent));
        }
    }
    assert_eq!(now, BEFORE, "{now:#x?}");
}
