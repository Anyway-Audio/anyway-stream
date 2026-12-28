// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The follower against what a leader and a network do, with the true error
//! known: leaders that are slewed, step or waver, and networks that are quiet,
//! jittered, loaded, lossy or longer one way than the other. Each case runs
//! twice on the same seed: as the follower is, and as it was before it told a
//! time that is off from noise ([`Follower::as_before`]).
//!
//! ```text
//! cargo test --release -p anyway-stream --lib follower::cases -- --include-ignored --nocapture --test-threads 1
//! ```

use super::*;

struct R(u64);
impl R {
    fn u(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn e(&mut self) -> f64 {
        -(1.0 - self.u()).ln()
    }
}

/// Seconds to ns ahead of the local clock.
type Phase = Box<dyn Fn(f64) -> f64 + Send + Sync>;
/// (seconds, to the follower, random, state) to ns late; below 0: lost.
type Late = Box<dyn Fn(f64, bool, &mut R, &mut f64) -> f64 + Send + Sync>;
/// Whether something is lost at a time, s.
type Drop = Box<dyn Fn(f64, &mut R) -> bool + Send + Sync>;
/// ns that a Sync's origin is wrong by.
type Stamp = Box<dyn Fn(&mut R) -> f64 + Send + Sync>;

const P0: i64 = 1_797_000_000_000_000_000;

struct Sc {
    name: String,
    /// The Sync interval, s.
    dt: f64,
    secs: f64,
    /// Judged from here on, s.
    from: f64,
    /// The least delay to the follower and from it, ns.
    path: (f64, f64),
    phase: Phase,
    late: Late,
    /// The Delay_Req interval the leader states.
    resp_log: i8,
    /// Whether a Delay_Resp is lost.
    drop: Drop,
    p2p: bool,
    /// What a Sync's origin is wrong by, ns.
    stamp: Stamp,
}

#[derive(Default, Clone, Debug)]
struct Out {
    /// Looks, 100 a second; those with a time.
    looks: u64,
    timed: u64,
    err2: f64,
    /// Largest error, ns, and when, s.
    worst: f64,
    worst_at: f64,
    /// Seconds over 10 us off, and those over 20 us off and called locked.
    over10: f64,
    said_locked: f64,
    /// The largest error while called locked, ns.
    worst_locked: f64,
    /// Looks at which the error was within the one stated.
    covered: u64,
    /// Times the lock was lost, and times it was called unsure.
    lost: u32,
    unsure: u32,
    unsure_s: f64,
    /// The largest move of the time given between two looks, beside its rate.
    jump: f64,
    /// What a playout that follows this time is moved by, ppm at most.
    pitch: f64,
    /// Every error, us.
    errs: Vec<f32>,
    /// The time given at each look (local time).
    given: Vec<(i64, ClockModel)>,
}

fn run(sc: &Sc, seed: u64, as_before: bool) -> Out {
    let (us, gm) = (tests::port(9), tests::port(1));
    let ns = |s: f64| (s * 1e9).round() as i64;
    let leaders = |local: i64| P0 + local + (sc.phase)(local as f64 / 1e9).round() as i64;
    let mut o = Out::default();
    let mut r = R(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut f = Follower::new(0, us);
    f.as_before = as_before;
    if sc.p2p {
        f.set_delay_mechanism(crate::peer_delay::DelayMechanism::P2P);
    }
    let header = |message_type, sequence_id, log_interval| Header {
        message_type,
        domain: 0,
        flags: 0,
        correction: 0,
        source: gm,
        sequence_id,
        log_interval,
    };
    let (mut there, mut back, mut last_rx) = (0.0f64, 0.0f64, 0i64);
    let log = -(1.0 / sc.dt).log2().round() as i8;
    let per_s = ((1.0 / sc.dt).round() as u64).max(1);
    let (mut had, mut unsure) = (false, false);
    let mut last: Option<(f64, i64)> = None;
    // The playout's loop (playout.rs: OMEGA, KP, KI, SMOOTHING_S).
    let (w, h) = (std::f64::consts::TAU * 0.1, 0.01);
    let (mut pos, mut integ, mut smooth) = (0.0f64, 0.0f64, 0.0f64);
    for k in 0..(sc.secs / sc.dt) as u64 {
        let t = k as f64 * sc.dt;
        let now = ns(t);
        if k % per_s == 0 || k == 1 {
            let h = header(ptp::ANNOUNCE, k as u16, 0);
            let bytes = ptp::write(&h, &Message::Announce(tests::announce(128, gm))).unwrap();
            f.handle_message(&bytes, now.max(last_rx));
        }
        let late = (sc.late)(t, true, &mut r, &mut there);
        if late >= 0.0 {
            let rx = (now + (sc.path.0 + late) as i64).max(last_rx + 1_000);
            last_rx = rx;
            let origin_ns = leaders(now) + (sc.stamp)(&mut r) as i64;
            let sync = Message::Sync { origin_ns };
            let bytes = ptp::write(&header(ptp::SYNC, k as u16, log), &sync).unwrap();
            f.handle_message(&bytes, rx);
        }
        let from = now.max(last_rx);
        if sc.p2p && k % per_s == 0 {
            let there = (sc.late)(t, true, &mut r, &mut there).max(0.0);
            let back = (sc.late)(t, false, &mut r, &mut back).max(0.0);
            f.link_delay(from, 21_000 + ((there + back) / 2.0) as i64);
        }
        for at in (from..(now + ns(sc.dt)).max(from + 1)).step_by(10_000_000) {
            if let Some((req, sequence)) = f.poll_delay_req(at) {
                f.delay_req_sent(sequence, at);
                if !(sc.drop)(t, &mut r) {
                    let late = (sc.late)(at as f64 / 1e9, false, &mut r, &mut back).max(0.0);
                    let answer = Message::DelayResp {
                        receive_ns: leaders(at + (sc.path.1 + late) as i64),
                        requesting: ptp::parse(&req).unwrap().0.source,
                    };
                    let h = header(ptp::DELAY_RESP, sequence, sc.resp_log);
                    let back_at = at + (sc.path.0 + sc.path.1 + late) as i64;
                    f.handle_message(&ptp::write(&h, &answer).unwrap(), back_at);
                }
            }
            let has = f.locked();
            if t < sc.from {
                had = has;
                continue;
            }
            o.looks += 1;
            o.lost += u32::from(had && !has);
            had = has;
            let status = f.status();
            let doubts = status.state == LockState::Unsure;
            o.unsure += u32::from(doubts && !unsure);
            unsure = doubts;
            let Some(given) = f.clock().filter(|_| has) else {
                last = None;
                continue;
            };
            o.timed += 1;
            let e = (given.ptp_ns(at) - leaders(at)) as f64;
            let off = e.abs();
            o.errs.push((off / 1e3) as f32);
            o.given.push((at, given));
            o.err2 += e * e;
            if off > o.worst {
                (o.worst, o.worst_at) = (off, t);
            }
            o.unsure_s += if doubts { h } else { 0.0 };
            if !doubts {
                o.worst_locked = o.worst_locked.max(off);
            }
            if off > 10_000.0 {
                o.over10 += h;
                o.said_locked += if doubts || off <= 20_000.0 { 0.0 } else { h };
            }
            o.covered += u64::from(off <= status.time_error_ns.unwrap_or(0) as f64);
            match last {
                Some((was, was_at)) => {
                    let run = given.drift * (at - was_at) as f64;
                    let ran = (sc.phase)(at as f64 / 1e9) - (sc.phase)(was_at as f64 / 1e9);
                    o.jump = o.jump.max((e - was + ran - run).abs());
                }
                None => (pos, integ, smooth) = (e, 0.0, 0.0),
            }
            last = Some((e, at));
            let x = (e - pos) * 1e-9;
            smooth += (x - smooth) * (h / 0.25);
            integ = (integ + w * w * smooth * h).clamp(-1e-3, 1e-3);
            let c = (2.0 * 0.707 * w * smooth + integ).clamp(-1e-3, 1e-3);
            pos += c * 1e9 * h;
            o.pitch = o.pitch.max(c.abs() * 1e6);
        }
    }
    o
}

fn sum(runs: &[Out]) -> Out {
    let mut s = Out::default();
    for o in runs {
        s.looks += o.looks;
        s.timed += o.timed;
        s.err2 += o.err2;
        if o.worst > s.worst {
            (s.worst, s.worst_at) = (o.worst, o.worst_at);
        }
        s.over10 = s.over10.max(o.over10);
        s.said_locked = s.said_locked.max(o.said_locked);
        s.worst_locked = s.worst_locked.max(o.worst_locked);
        s.covered += o.covered;
        s.lost += o.lost;
        s.unsure += o.unsure;
        s.unsure_s += o.unsure_s;
        s.jump = s.jump.max(o.jump);
        s.pitch = s.pitch.max(o.pitch);
        s.errs.extend(&o.errs);
    }
    s.errs.sort_by(f32::total_cmp);
    s
}

impl Out {
    fn rms_us(&self) -> f64 {
        (self.err2 / self.timed.max(1) as f64).sqrt() / 1e3
    }

    fn line(&self) -> String {
        let q = |p: f64| self.errs[((self.errs.len() - 1) as f64 * p) as usize];
        format!(
            "median {:.1} p99 {:.1} rms {:.1} worst {:.1} us @{:.0}; over 10 us {:.1} s, over 20 us and called locked {:.1} s (to {:.0} us); stated holds {:.2} %; lost {} unsure {} ({:.0} s); jump {:.1} us pitch {:.0} ppm",
            q(0.5), q(0.99), self.rms_us(), self.worst / 1e3, self.worst_at, self.over10,
            self.said_locked, self.worst_locked / 1e3,
            100.0 * self.covered as f64 / self.timed.max(1) as f64,
            self.lost, self.unsure, self.unsure_s, self.jump / 1e3, self.pitch,
        )
    }
}

/// Ten seeds, before and after, printed.
fn both(sc: &Sc) -> (Out, Out) {
    let of = |as_before| sum(&(1..=10).map(|s| run(sc, s, as_before)).collect::<Vec<_>>());
    let (was, is) = (of(true), of(false));
    println!(
        "{}\n  before {}\n  after  {}",
        sc.name,
        was.line(),
        is.line()
    );
    (was, is)
}

fn uni(j: f64) -> Late {
    Box::new(move |_, _, r, _| j * r.u())
}
fn cube(j: f64) -> Late {
    Box::new(move |_, _, r, _| j * r.u().powi(3))
}
fn exp(j: f64) -> Late {
    Box::new(move |_, _, r, _| j * r.e())
}
fn busy() -> Late {
    Box::new(move |t, _, r, _| {
        let load = 0.5 + ((t / 7.0).floor() * 1.7).sin().abs() * 1.5;
        8e3 * load * r.e() + if r.u() < 0.15 { 60e3 * r.e() } else { 0.0 }
    })
}
/// lateness correlated: an AR(1) load level times exponential
fn corr(j: f64, a: f64) -> Late {
    Box::new(move |_, _, r, s| {
        *s = a * *s + (1.0 - a * a).sqrt() * (r.e() - 1.0);
        (j * (s.abs() + 0.2 * r.e())).max(0.0)
    })
}

fn slewed(rate: f64, tau: f64) -> Phase {
    Box::new(move |t| {
        let gone = if t > 60.0 {
            1.0 - (-(t - 60.0) / tau).exp()
        } else {
            0.0
        };
        76e3 * t + rate * 1e9 * tau * gone
    })
}

fn sc(name: String, phase: Phase, late: Late) -> Sc {
    Sc {
        name,
        dt: 0.125,
        secs: 200.0,
        from: 40.0,
        path: (21e3, 21e3),
        phase,
        late,
        resp_log: 0,
        drop: Box::new(|_, _| false),
        p2p: false,
        stamp: Box::new(|_| 0.0),
    }
}

fn steady(name: &str, late: Late) -> Sc {
    let mut s = sc(name.into(), Box::new(|t| 12e3 * t), late);
    s.secs = 600.0;
    s
}

fn lossy(share: f64) -> Late {
    Box::new(move |_, _, r, _| if r.u() < share { -1.0 } else { 2e3 * r.u() })
}

/// A leader that is slewed now and then, loads that come and go one way or
/// both, answers lost, any interval of asking, either delay mechanism.
fn any_world(seed: u64) -> Sc {
    let mut r = R(seed.wrapping_mul(0xd134_2543_de82_ef95) | 1);
    for _ in 0..8 {
        r.u();
    }
    // Slews: from when, how fast, and how fast they die away.
    let slews: Vec<(f64, f64, f64)> = (0..1 + (3.0 * r.u()) as usize)
        .map(|_| {
            let rate = 300e-6 * r.u().powi(2) * if r.u() < 0.5 { -1.0 } else { 1.0 };
            (45.0 + 150.0 * r.u(), rate, 5.0 * 60f64.powf(r.u()))
        })
        .collect();
    let drift = 100e-6 * r.u() - 50e-6;
    let phase = move |t: f64| {
        let slewed = slews.iter().filter(|(at, ..)| t > *at);
        let gone = slewed.map(|(at, rate, dies)| rate * dies * (1.0 - (-(t - at) / dies).exp()));
        1e9 * (drift * t + gone.sum::<f64>())
    };
    // Loads: from when, for how long, how late, and which way.
    let loads: Vec<(f64, f64, f64, usize)> = (0..(4.0 * r.u()) as usize)
        .map(|_| {
            let late = 10e3 * 80f64.powf(r.u());
            (
                200.0 * r.u(),
                0.5 * 60f64.powf(r.u()),
                late,
                (3.0 * r.u()) as usize,
            )
        })
        .collect();
    let noise = [400.0, 400.0, 5e3, 20e3][(4.0 * r.u()) as usize];
    let late = move |t: f64, forward, r: &mut R, _: &mut f64| {
        let way = usize::from(forward);
        let held_up = loads
            .iter()
            .filter(|(at, last, _, to)| (*at..at + last).contains(&t) && (*to == way || *to == 2))
            .map(|(.., late, _)| late * (1.0 + 0.1 * r.u()))
            .sum::<f64>();
        noise * r.u() + held_up
    };
    let mut s = sc(format!("world {seed}"), Box::new(phase), Box::new(late));
    s.dt = if r.u() < 0.2 { 1.0 } else { 0.125 };
    s.resp_log = [-3, 0, 0, 1, 3, 5][(6.0 * r.u()) as usize];
    s.p2p = r.u() < 0.2;
    let lost = [0.0, 0.0, 0.3, 0.8, 1.0][(5.0 * r.u()) as usize];
    let from = 200.0 * r.u();
    s.drop = Box::new(move |t, r| t > from && r.u() < lost);
    s
}

/// What else goes wrong: a leader that steps, wavers or climbs from one rate
/// to the next; queues of every shape, that stay or fill; Syncs lost; and
/// Follow_Ups stamped late, one in a hundred or in twenty.
fn harder_world(seed: u64) -> Sc {
    use std::f64::consts::TAU;
    let mut r = R(seed.wrapping_mul(0xa076_1d64_78bd_642f) | 1);
    for _ in 0..9 {
        r.u();
    }
    let drift = 1e5 * (r.u() - 0.5);
    let kind = (6.0 * r.u()) as usize;
    let at = 50.0 + 100.0 * r.u();
    let sign = if r.u() < 0.5 { -1.0 } else { 1.0 };
    let (a, b, c) = (r.u(), r.u(), r.u());
    let phase = move |t: f64| {
        let x = (t - at).max(0.0);
        let moved = match kind {
            0 => 0.0,
            1 if x > 0.0 => 2e4 * 200f64.powf(a),
            1 => 0.0,
            2 => {
                let (rate, per) = (20e3 * a * a, 3.0 * 100f64.powf(b));
                rate * per / TAU * (TAU * t / per).sin()
            }
            3 => {
                let climbs = x.min(5.0 + 40.0 * b);
                8e3 * a * a * climbs * (x - climbs / 2.0)
            }
            4 => (x / (5.0 + 40.0 * b)).floor() * 3e4 * a,
            _ => {
                let step = if x > 0.0 { 9e5 * (b - 0.5) } else { 0.0 };
                2e5 * a * 30.0 * (1.0 - (-x / 30.0).exp()) - step
            }
        };
        drift * t + sign * moved
    };
    let noise = match (6.0 * r.u()) as usize {
        0 => uni(400.0),
        1 => uni(5e3),
        2 => uni(20e3),
        3 => busy(),
        4 => corr(5e3 + 15e3 * c, 0.5 + 0.49 * r.u()),
        _ => cube(3e5 * r.u()),
    };
    let load = (5.0 * r.u()) as usize;
    let most = 1e4 * 80f64.powf(r.u());
    let (from, lasts) = (200.0 * r.u(), 0.3 * 60f64.powf(r.u()));
    let (way, every) = ((3.0 * r.u()) as usize, 5.0 + 50.0 * r.u());
    let lost = [0.0, 0.0, 0.02, 0.3][(4.0 * r.u()) as usize];
    let late = move |t: f64, forward, r: &mut R, state: &mut f64| {
        if forward && r.u() < lost {
            return -1.0;
        }
        let part = t % every;
        let held_up = match load {
            2 if part < lasts => most * (1.0 + 0.1 * r.u()),
            3 if t > from => most,
            4 if part < lasts => most * part / lasts,
            _ => 0.0,
        };
        let on = way == 2 || (way == 1) == forward;
        noise(t, forward, r, state) + if on { held_up } else { 0.0 }
    };
    let mut s = sc(
        format!("harder world {seed}"),
        Box::new(phase),
        Box::new(late),
    );
    s.dt = [0.0625, 0.125, 0.125, 0.125, 0.5, 1.0][(6.0 * r.u()) as usize];
    s.resp_log = [-3, 0, 0, 0, 2, 5][(6.0 * r.u()) as usize];
    s.p2p = r.u() < 0.1;
    let lost = [0.0, 0.0, 0.3, 1.0][(4.0 * r.u()) as usize];
    let from = 150.0 * r.u();
    s.drop = Box::new(move |t, r| t > from && r.u() < lost);
    let wrong = [0.0, 0.0, 0.0, 0.01, 0.05][(5.0 * r.u()) as usize];
    let by = 1e4 * 60f64.powf(r.u()) * if r.u() < 0.8 { 1.0 } else { -1.0 };
    s.stamp = Box::new(move |r| if r.u() < wrong { by } else { 0.0 });
    s
}

/// A leader slewed as an NTP client slews one, on a quiet network (185 ppm was
/// seen on a Raspberry Pi): the state and the error stated show it from the
/// first Syncs that do.
#[test]
fn a_slewed_leader_is_not_called_locked() {
    for ppm in [185.0f64, -185.0, 50.0, -50.0] {
        for dt in [0.125, 1.0] {
            let mut s = sc(
                format!("slew {ppm} ppm, a Sync every {dt} s"),
                slewed(ppm * 1e-6, 256.0),
                uni(400.0),
            );
            s.dt = dt;
            let (was, is) = both(&s);
            // Four Syncs, late ones from 30 us on, and the wait for a fifth.
            let most = 5.0 * dt * ppm.abs() * 1e3 + 30e3;
            assert!(
                is.said_locked <= 6.0 * dt,
                "{ppm} {dt}: {:.2} s",
                is.said_locked
            );
            assert!(is.worst_locked < most, "{ppm} {dt}: {:.0}", is.worst_locked);
            // And it is right again sooner, at the usual rate much sooner.
            assert!(is.worst < 1.01 * was.worst && is.rms_us() < was.rms_us());
            assert!(dt > 0.5 || is.rms_us() < 0.5 * was.rms_us(), "{ppm} {dt}");
            // Nobody hears it go: half a cent.
            assert!(is.pitch < 300.0, "{ppm} {dt}: {:.0} ppm", is.pitch);
            // All but the first two Syncs of ten slews.
            let uncovered = (is.timed - is.covered) as f64 / 1000.0;
            assert!(uncovered <= 5.0 * dt, "{ppm} {dt}: {uncovered:.2} s a run");
            assert_eq!(is.lost, 0);
        }
    }
}

/// And on a noisy network nothing flickers: a lock that held is held, and it
/// is not called unsure.
#[test]
fn a_noisy_network_does_not_make_it_flicker() {
    for (name, late) in noisy() {
        let (was, is) = both(&steady(name, late));
        assert_eq!((is.lost, was.lost), (0, 0), "{name}");
        // Ten times ten minutes. A load that lasts for seconds does draw the
        // time off, so there it may.
        let most = if name.starts_with("loads") { 60 } else { 1 };
        assert!(is.unsure <= most, "{name}: {} times", is.unsure);
    }
}

fn noisy() -> Vec<(&'static str, Late)> {
    vec![
        ("quiet, 0.4 us", uni(400.0)),
        ("jitter 20 us", uni(20e3)),
        ("jitter 300 us", uni(300e3)),
        ("exponential 20 us", exp(20e3)),
        ("queues to 400 us", cube(400e3)),
        ("busy", busy()),
        ("loads that last, 10 us", corr(10e3, 0.9)),
        ("loads that last long, 10 us", corr(10e3, 0.99)),
        ("10 % lost", lossy(0.1)),
        ("30 % lost", lossy(0.3)),
    ]
}

fn longer(from: f64, by: f64) -> Late {
    Box::new(move |t, _, r, _| 400.0 * r.u() + if t > from { by } else { 0.0 })
}

/// The way to the leader grows past 10 ms after the lock: no path delay over
/// that is taken, so there is no time, instead of one that is off by all of it.
#[test]
fn a_way_grown_too_long_gives_no_time() {
    for p2p in [false, true] {
        let mut s = steady("the way grows by 12 ms", longer(100.0, 12e6));
        (s.secs, s.p2p) = (160.0, p2p);
        let mut out = run(&s, 1, false);
        out.errs.sort_by(f32::total_cmp);
        println!("{} P2P {p2p}: {}", s.name, out.line());
        assert!(
            out.said_locked < 2.5,
            "called locked for {:.1} s",
            out.said_locked
        );
        assert!(out.over10 < 8.0, "a time for {:.1} s", out.over10);
    }
}

/// And when it is short again, so is the path delay, and the time right.
#[test]
fn a_way_short_again_gives_the_time_again() {
    for seed in 1..=20 {
        let mut s = steady(
            "12 ms longer for 60 s",
            Box::new(|t, _, r, _| {
                400.0 * r.u()
                    + if (100.0..160.0).contains(&t) {
                        12e6
                    } else {
                        0.0
                    }
            }),
        );
        (s.secs, s.from) = (260.0, 150.0);
        let out = run(&s, seed, false);
        assert!(
            out.worst < 10_000.0,
            "seed {seed}: {:.0} us",
            out.worst / 1e3
        );
        assert!(out.timed as f64 > 0.85 * out.looks as f64, "seed {seed}");
    }
}

/// One direction busy, so that Delay_Reqs wait and Syncs do not: the time is
/// right by the path delay held, and stays.
#[test]
fn a_few_delay_reqs_held_up_do_not_take_the_time() {
    let late = |t: f64, forward: bool, r: &mut R, _: &mut f64| {
        400.0 * r.u()
            + if !forward && t % 60.0 < 8.0 {
                25e6
            } else {
                0.0
            }
    };
    let out = run(
        &steady("Delay_Reqs held up for 8 s", Box::new(late)),
        1,
        false,
    );
    assert_eq!(out.lost, 0);
    assert!(out.worst < 10_000.0, "{:.0} us", out.worst / 1e3);
}

fn worlds() -> usize {
    std::env::var("ANYWAY_STREAM_WORLDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(if cfg!(debug_assertions) { 60 } else { 600 })
}

/// In worlds of every kind, the same seeds before and after: how the largest and
/// the RMS error, the locks and what a playout hears compare.
fn compare(world: fn(u64) -> Sc, name: &str, most_worse: usize) {
    let worlds = worlds() as u64;
    let (mut all, mut worse, mut lost, mut changed) = ([0.0; 2], Vec::new(), Vec::new(), 0);
    let (mut over, mut locked, mut louder, mut better) = ([0.0; 2], [0.0; 2], Vec::new(), 0);
    let from = std::env::var("ANYWAY_STREAM_WORLDS_FROM").ok();
    let from: u64 = from.and_then(|n| n.parse().ok()).unwrap_or(1);
    for seed in from..from + worlds {
        let sc = world(seed);
        let (was, is) = (run(&sc, seed, true), run(&sc, seed, false));
        all = [all[0] + was.err2, all[1] + is.err2];
        over = [over[0] + was.over10, over[1] + is.over10];
        locked = [locked[0] + was.said_locked, locked[1] + is.said_locked];
        changed += u32::from(was.err2 != is.err2);
        let by =
            (is.worst - 1.3 * was.worst - 20e3).max((is.rms_us() - 1.3 * was.rms_us() - 5.0) * 1e3);
        if by > 0.0 {
            println!(
                "  W {seed}: worst {:.0} was {:.0} us @{:.0}, rms {:.1} was {:.1}",
                is.worst / 1e3,
                was.worst / 1e3,
                is.worst_at,
                is.rms_us(),
                was.rms_us()
            );
            worse.push(seed);
        }
        better += u32::from(was.worst > 1.3 * is.worst + 20e3);
        if is.lost > was.lost {
            lost.push((seed, was.lost, is.lost));
        }
        if is.pitch > was.pitch.max(200.0) * 1.3 {
            louder.push((seed, was.pitch as i64, is.pitch as i64));
        }
    }
    println!(
        "{name}: {worlds} worlds, {changed} changed; error squared {:.3} of before; over 10 us {:.0} s, was {:.0}; over 20 us and called locked {:.0} s, was {:.0}; largest error better in {better}, worse in {}: {worse:?}; louder in {louder:?}",
        all[1] / all[0], over[1], over[0], locked[1], locked[0], worse.len(),
    );
    assert_eq!(lost, [], "locks lost more often: (seed, before, after)");
    assert!(all[1] <= 1.001 * all[0], "the errors are larger");
    assert!(worse.len() <= most_worse, "{worse:?}");
    assert!(louder.iter().all(|&(.., is)| is < 800), "{louder:?}");
}

/// The same networks, and a leader that keeps its rate: what a shorter line
/// costs when there is nothing to gain by it.
fn steady_leader(mut world: Sc, seed: u64) -> Sc {
    let ppm = (seed % 101) as f64 - 50.0;
    world.phase = Box::new(move |t| 1e3 * ppm * t);
    world
}

#[test]
fn a_noisy_network_costs_nothing() {
    compare(|seed| steady_leader(any_world(seed), seed), "loads", 0);
    let harder = |seed| steady_leader(harder_world(seed), seed);
    compare(harder, "harder networks", 0);
}

/// Where a load comes within seconds of a slew, the shorter line follows it
/// further than the longer one did: in one world of a thousand.
#[test]
fn few_worlds_are_worse_than_before() {
    compare(any_world, "slews and loads", worlds() / 500);
}

/// Among them leaders that step by up to 0.9 ms: where the time was a little
/// more off before such a step, the largest error is larger.
#[test]
fn nor_are_harder_worlds_but_for_a_few_steps() {
    compare(harder_world, "harder", 1 + worlds() / 500);
}

/// What a card plays by the time given while the leader is slewed: no jump, no
/// silence, no block counted again, and a pitch within a cent of the tone's (577
/// ppm), the leader's own 76 and 185 ppm in it.
#[test]
fn a_correction_is_not_heard() {
    struct Tone;
    impl crate::playout::FrameSource for Tone {
        fn read_frames(&mut self, position: u32, out: &mut [f32]) {
            for (n, sample) in out.iter_mut().enumerate() {
                let turns = f64::from(position.wrapping_add(n as u32)) / 48.0;
                *sample = (turns * std::f64::consts::TAU).sin() as f32 * 0.5;
            }
        }
    }
    for ppm in [185.0, -185.0] {
        let world = sc("slew".into(), slewed(ppm * 1e-6, 256.0), uni(400.0));
        let hear = |as_before| {
            let given = run(&world, 1, as_before).given;
            let mut playout = crate::playout::Playout::new(1, 48_000, 48_000);
            let (mut most, mut step, mut last) = (0.0f64, 0.0f32, None::<f32>);
            let mut out = vec![0.0; 480];
            let mut now = given[0].0;
            let mut models = given.iter().peekable();
            let mut model = given[0].1;
            while now < given[given.len() - 1].0 {
                while let Some((_, next)) = models.next_if(|(at, _)| *at <= now) {
                    model = *next;
                }
                let frames = (model.ptp_ns(now) - P0) as f64 * 48e-6;
                let target = (frames as u32, frames.fract());
                playout.render_timed(&mut Tone, target, &mut out, now);
                for &sample in &out {
                    step = step.max(last.map_or(0.0, |last| (sample - last).abs()));
                    last = Some(sample);
                }
                // Once the playout has found the leader's rate.
                if now > 55_000_000_000 {
                    most = most.max(playout.stats().correction_ppm.abs());
                }
                now += 10_000_000;
            }
            let counts = playout.delivery().counts();
            assert_eq!((playout.stats().resyncs, counts.silent_frames), (0, 0));
            (most, step)
        };
        let (was, is) = (hear(true), hear(false));
        println!("{ppm} ppm: corrected by {:.0} ppm at most, was {:.0}; largest step between samples {:.4}, was {:.4}", is.0, was.0, is.1, was.1);
        assert!(is.0 < 577.0, "{ppm}: {:.0}", is.0);
        // A tone of 1 kHz at half scale moves by 0.0654 a sample.
        assert!(is.1 < 0.0656, "{ppm}: {}", is.1);
    }
}
