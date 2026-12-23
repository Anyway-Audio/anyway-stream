// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! How fast `anyway ptp sys` has the system clock in step after each of
//! the things that take its leader away: a simulation of the real
//! follower ([`crate::follower`]), the real [`PtpSys`] and the real servo,
//! on clocks and a network made here, with the truth known. In brackets,
//! what each was while the servo filtered the follower's time again and
//! learnt the leader's rate for itself.
//!
//! The packets' lateness is a busy machine's: 15 µs of path, several
//! microseconds of scheduling on every packet, tens on one in seven, more
//! or less every few seconds, about as in network namespaces on a loaded
//! desktop (2026-12-22).

use anyway_ptp_servo::sim::Rng;

use super::ptp_sys::{Followed, Leader, PtpSys, Trust, VirtualClock};
use super::sys::SysConfig;
use super::utc_offset::UtcOffset;
use crate::follower::{Follower, LockState};
use crate::net::ClockReading;
use crate::proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};

const S: f64 = 1e9;
const START: i64 = 1_800_000_000 * 1_000_000_000;
const TAI: i64 = 37 * 1_000_000_000;
/// flagField: ptpTimescale and timeTraceable (IEEE 1588-2019 Table 37).
const PTP_TIMESCALE: u16 = 0x0008;
const TIME_TRACEABLE: u16 = 0x0010;
/// 8 Syncs a second.
const TICK_S: f64 = 0.125;

/// A leader: its clock less the first leader's, ns, its rate, ppb, and
/// when it is on the air.
#[derive(Clone, Copy)]
struct Source {
    id: u8,
    ahead_ns: f64,
    fast_ppb: f64,
    from_s: f64,
    to_s: f64,
}

struct World {
    rng: Rng,
    /// The local raw clock less true time, ns, and its rate, ppb.
    raw_ahead: f64,
    raw_ppb: f64,
    system: VirtualClock,
    follower: Follower,
    ptp: PtpSys,
    sources: Vec<Source>,
    /// The leader's time steps by so much at this moment.
    step: Option<(f64, f64)>,
    /// The leader's clock is slewed from then on: its rate changes by so
    /// much, ppb, dying away over 256 s.
    slew: Option<(f64, f64)>,
    /// No packet passes between these times.
    cut: Option<(f64, f64)>,
    t_s: f64,
    tick: u64,
    next_update: f64,
    sequence: u16,
}

fn identity(id: u8) -> PortIdentity {
    PortIdentity {
        clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, id]),
        port: 1,
    }
}

impl World {
    fn new(seed: u64, sources: Vec<Source>) -> World {
        let mut rng = Rng::new(seed);
        let raw_ppb = 60_000.0 * rng.uniform() - 30_000.0;
        // The system clock starts 12 ms off.
        let mut system = VirtualClock::default();
        system.apply(super::Action::Step(START - TAI - 988_000_000), 0);
        World {
            raw_ahead: 0.0,
            raw_ppb,
            system,
            follower: Follower::new(0, identity(99)),
            ptp: PtpSys::new(
                config(),
                Trust {
                    max_step_ns: 0.0,
                    ..Trust::default()
                },
                false,
                0.0,
            ),
            sources,
            step: None,
            slew: None,
            cut: None,
            t_s: 0.0,
            tick: 0,
            next_update: rng.uniform(),
            sequence: 0,
            rng,
        }
    }

    fn late(&mut self) -> f64 {
        let e = |u: f64| -(1.0 - u).ln();
        // How busy the machine is changes every few seconds.
        let busy = 0.5 + ((self.t_s / 7.0).floor() * 1.7).sin().abs() * 1.5;
        let mut late = 15_000.0 + 8_000.0 * busy * e(self.rng.uniform());
        if self.rng.uniform() < 0.15 {
            late += 60_000.0 * e(self.rng.uniform());
        }
        late
    }

    /// The local raw clock at true time `t_ns` near now.
    fn raw(&self, t_ns: f64) -> i64 {
        (t_ns + self.raw_ahead + (t_ns - self.t_s * S) * self.raw_ppb * 1e-9) as i64 + 1_000_000_000
    }

    fn ptp_time(&self, source: &Source, t_ns: f64) -> i64 {
        let stepped = self
            .step
            .map_or(0.0, |(at, by)| if t_ns >= at * S { by } else { 0.0 });
        let slewed = self.slew.map_or(0.0, |(at, ppb)| {
            let run = (t_ns / S - at).max(0.0);
            ppb * 256.0 * (1.0 - (-run / 256.0).exp())
        });
        START + (t_ns + source.ahead_ns + t_ns * source.fast_ppb * 1e-9 + stepped + slewed) as i64
    }

    fn header(&self, kind: u8, source: &Source, sequence: u16, log: i8) -> Header {
        Header {
            message_type: kind,
            domain: 0,
            flags: ptp::FLAG_TWO_STEP | PTP_TIMESCALE | TIME_TRACEABLE,
            correction: 0,
            source: identity(source.id),
            sequence_id: sequence,
            log_interval: log,
        }
    }

    /// The leader that leads at `t`: the last on the list on the air.
    fn leading(&self, t: f64) -> Option<Source> {
        if self.cut.is_some_and(|(a, b)| t >= a && t < b) {
            return None;
        }
        self.sources
            .iter()
            .rev()
            .find(|s| t >= s.from_s && t < s.to_s)
            .copied()
    }

    /// One Sync interval. Returns the system clock's error against the
    /// leader's time (the one leading, or `last`), ns.
    fn run(&mut self, last: &mut Source) -> f64 {
        let now = self.t_s * S;
        if let Some(s) = self.leading(self.t_s) {
            *last = s;
            if self.tick.is_multiple_of(8) {
                let body = Announce {
                    origin_ns: 0,
                    utc_offset: 37,
                    // A later source is the better clock.
                    priority1: 128 - s.id,
                    clock_class: 6,
                    clock_accuracy: 0x21,
                    variance: 0x4e5d,
                    priority2: 128,
                    grandmaster: identity(s.id).clock,
                    steps_removed: 0,
                    time_source: 0x20,
                };
                let bytes = ptp::write(
                    &self.header(ptp::ANNOUNCE, &s, (self.tick / 8) as u16, 0),
                    &Message::Announce(body),
                )
                .unwrap();
                self.follower
                    .handle_message(&bytes, self.raw(now + 30_000.0));
            }
            self.sequence = self.sequence.wrapping_add(1);
            let arrival = self.late();
            let at = self.raw(now + 100_000.0 + arrival);
            let sync = ptp::write(
                &self.header(ptp::SYNC, &s, self.sequence, -3),
                &Message::Sync { origin_ns: 0 },
            )
            .unwrap();
            let follow_up = ptp::write(
                &self.header(ptp::FOLLOW_UP, &s, self.sequence, -3),
                &Message::FollowUp {
                    precise_origin_ns: self.ptp_time(&s, now + 100_000.0),
                },
            )
            .unwrap();
            self.follower.handle_message(&sync, at);
            self.follower.handle_message(&follow_up, at + 20_000);
        }
        let asks = now + 60_000_000.0 * self.rng.uniform() + 1_000_000.0;
        if let Some((request, sequence)) = self.follower.poll_delay_req(self.raw(asks)) {
            self.follower.delay_req_sent(sequence, self.raw(asks));
            if let Some(s) = self.leading(self.t_s) {
                let requesting = ptp::parse(&request).unwrap().0.source;
                let arrival = asks + self.late();
                let answer = ptp::write(
                    &self.header(ptp::DELAY_RESP, &s, sequence, 0),
                    &Message::DelayResp {
                        receive_ns: self.ptp_time(&s, arrival),
                        requesting,
                    },
                )
                .unwrap();
                self.follower
                    .handle_message(&answer, self.raw(arrival + 60_000.0));
            }
        }
        let end = self.t_s + TICK_S;
        while self.next_update < end {
            self.update(self.next_update * S);
            self.next_update += 1.0;
        }
        let error = {
            let local = self.raw(end * S);
            (self.system.at(local) + TAI - self.ptp_time(last, end * S)) as f64
        };
        self.raw_ahead += TICK_S * self.raw_ppb;
        self.raw_ppb += 1.0 * TICK_S.sqrt() * self.rng.gauss();
        self.t_s = end;
        self.tick += 1;
        error
    }

    fn update(&mut self, t_ns: f64) {
        let local = self.raw(t_ns);
        let status = self.follower.status();
        let leader = match (
            status.grandmaster,
            status.master,
            self.follower.grandmaster_quality(),
        ) {
            (Some(grandmaster), Some(master), Some(quality)) => Some(Leader {
                grandmaster,
                master,
                quality,
                path_delay_ns: status.path_delay_ns,
                time_error_ns: status.time_error_ns,
                sync_age_ns: status.sync_age_ns,
                refusing_syncs: status.refusing_syncs,
                time_std_ns: status.time_std_ns,
                rate_std_ppb: status.rate_std_ppb,
                card_stamps: false,
            }),
            _ => None,
        };
        let followed = Followed {
            model: self.follower.clock(),
            state: status.state,
            leader,
        };
        let clocks = ClockReading {
            local_before_ns: local - 20,
            wall_ns: self.system.at(local),
            local_after_ns: local + 20,
        };
        let actions = match self.ptp.reading(&followed, &clocks) {
            Ok(r) => self.ptp.take(r, UtcOffset::given(37), false, local),
            Err(_) => self.ptp.failed(t_ns / S, local),
        };
        for action in actions {
            self.system.apply(action, local);
        }
    }
}

/// What `anyway ptp sys` runs with on software stamps.
fn config() -> SysConfig {
    let mut c = SysConfig::default();
    c.utc_offset = UtcOffset::given(37);
    c.steps.first_step_threshold_ns = 20_000.0;
    c.steps.step_threshold_ns = 128e6;
    c
}

/// From an event at `from_s`: seconds until the error is under `bound_ns`
/// for good (30 s at least), and the largest error in the 60 s after.
struct Settled {
    within_s: f64,
    worst_ns: f64,
}

fn settle(world: &mut World, from_s: f64, bound_ns: f64) -> Settled {
    let mut last = world.sources[0];
    while world.t_s < from_s {
        world.run(&mut last);
    }
    let (mut since, mut worst) = (None, 0.0f64);
    while world.t_s < from_s + 90.0 {
        let e = world.run(&mut last).abs();
        if world.t_s < from_s + 60.0 {
            worst = worst.max(e);
        }
        if e < bound_ns {
            since.get_or_insert(world.t_s);
        } else {
            since = None;
        }
    }
    Settled {
        within_s: since.map_or(f64::INFINITY, |s| s - from_s),
        worst_ns: worst,
    }
}

const FIRST: Source = Source {
    id: 1,
    ahead_ns: 0.0,
    fast_ppb: 0.0,
    from_s: 0.0,
    to_s: f64::INFINITY,
};

/// The median and the 90th percentile over the seeds.
struct Over {
    within_s: (f64, f64),
    worst_ns: (f64, f64),
}

fn over_seeds(name: &str, bound_us: f64, run: impl Fn(u64) -> (World, f64)) -> Over {
    let (mut within, mut worst): (Vec<f64>, Vec<f64>) = (1..=40)
        .map(|seed| {
            let (mut world, from) = run(seed);
            let s = settle(&mut world, from, 1e3 * bound_us);
            (s.within_s, s.worst_ns)
        })
        .unzip();
    within.sort_by(f64::total_cmp);
    worst.sort_by(f64::total_cmp);
    let of = Over {
        within_s: (within[20], within[36]),
        worst_ns: (worst[20], worst[36]),
    };
    println!(
        "{name}: within {bound_us} µs after {:.1} s (median), {:.1} (p90); worst {:.1} µs, {:.1}",
        of.within_s.0,
        of.within_s.1,
        of.worst_ns.0 / 1e3,
        of.worst_ns.1 / 1e3
    );
    of
}

/// 3.9 s, of which the follower's lock and its rate are 3; 6.8 s in one run
/// in ten (16.9 and 27.8).
#[test]
fn a_cold_start() {
    let of = over_seeds("cold start", 20.0, |seed| {
        (World::new(seed, vec![FIRST]), 0.0)
    });
    assert!(of.within_s.0 < 5.0 && of.within_s.1 < 9.0);
}

/// Holdover, and a relock with little to settle: 7 µs off, 20 in one run in
/// ten (4 and 10).
#[test]
fn a_link_lost_for_30_s() {
    let of = over_seeds("link back", 20.0, |seed| {
        let mut w = World::new(seed, vec![FIRST]);
        w.cut = Some((150.0, 180.0));
        (w, 180.0)
    });
    assert!(of.within_s.0 < 1.0 && of.within_s.1 < 5.0);
    assert!(of.worst_ns.1 < 25_000.0);
}

/// 4.0 s; 7.5 s in one run in ten (16.8 and 26.9): a new leader's rate is measured
/// afresh, not taken from the last one's.
#[test]
fn a_better_leader_200_us_off() {
    let of = over_seeds("better leader", 20.0, |seed| {
        let better = Source {
            id: 2,
            ahead_ns: 200_000.0,
            fast_ppb: 3_000.0,
            from_s: 150.0,
            to_s: f64::INFINITY,
        };
        (World::new(seed, vec![FIRST, better]), 150.0)
    });
    assert!(of.within_s.0 < 5.0 && of.within_s.1 < 9.0);
}

/// 3.1 s; 6.8 s in one run in ten (9.4 and 10). The step guard is off here; where it is on, it is asked
/// before the servo is.
#[test]
fn the_leader_steps_3_s() {
    let of = over_seeds("leader steps", 20.0, |seed| {
        let mut w = World::new(seed, vec![FIRST]);
        w.step = Some((150.0, 3e9));
        (w, 150.0)
    });
    assert!(of.within_s.0 < 5.0 && of.within_s.1 < 9.0);
}

/// To within 100 µs in 4 s, 7 in one run in ten, and 0.4 ms off at the
/// most, 0.6 (81 s, and 1.6 ms).
#[test]
fn the_leader_is_slewed_by_179_ppm() {
    let of = over_seeds("leader slewed", 100.0, |seed| {
        let mut w = World::new(seed, vec![FIRST]);
        w.slew = Some((150.0, -179_000.0));
        (w, 150.0)
    });
    assert!(of.within_s.1 < 10.0);
    assert!(of.worst_ns.1 < 700_000.0);
}

/// The price: 0.65 µs (0.59) in the median, 3.0 (2.5) in one second of a
/// hundred, 0.04 (0.02) from one second to the next.
#[test]
fn in_the_steady_state() {
    let mut all = Vec::new();
    // From one second to the next: the time deviation at 1 s.
    let (mut wobble, mut n) = (0.0, 0);
    for seed in 1..=40 {
        let mut w = World::new(seed, vec![FIRST]);
        let mut last = FIRST;
        while w.t_s < 120.0 {
            w.run(&mut last);
        }
        let mut seconds = Vec::new();
        while w.t_s < 420.0 {
            let error = w.run(&mut last);
            all.push(error.abs());
            if w.tick.is_multiple_of(8) {
                seconds.push(error);
            }
        }
        for x in seconds.windows(3) {
            wobble += (x[2] - 2.0 * x[1] + x[0]).powi(2);
            n += 1;
        }
        assert_eq!(w.follower.status().state, LockState::Locked);
    }
    all.sort_by(f64::total_cmp);
    let at = |per_mille: usize| all[all.len() * per_mille / 1000] / 1e3;
    let wobble = (wobble / 6.0 / f64::from(n)).sqrt() / 1e3;
    println!(
        "steady: median {:.2} µs, p99 {:.2}, p99.9 {:.2}, time deviation at 1 s {wobble:.3}",
        at(500),
        at(990),
        at(999)
    );
    assert!(at(500) < 0.8 && at(999) < 6.0 && wobble < 0.08);
}
