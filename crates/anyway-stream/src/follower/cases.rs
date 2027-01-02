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
    /// Whether it is followed by address.
    by_address: bool,
    /// Which clock leads at a time, s.
    leader: fn(f64) -> u8,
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
    /// Seconds in which the time was off by over 20 us more than stated, but
    /// for what no exchange of messages shows ([`Unseen`]); the longest of them
    /// in a row, in Sync intervals; and the most by which it was, ns.
    short_s: f64,
    short_run: u32,
    short_most: f64,
    /// Seconds without a time, and those unsure of one within 20 us.
    timeless_s: f64,
    unsure_right_s: f64,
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
    /// When a change of the path delay began or ceased to stand, s.
    told: Vec<(f64, bool)>,
    /// The last look: the status, and the error, ns.
    last: Option<(Status, f64)>,
}

/// How far off the time may be with nothing to show it: half of what the
/// quickest exchange of the last two minutes, that has a path delay of a LAN, was held
/// up by.
#[derive(Default)]
struct Unseen(VecDeque<(f64, f64)>);

impl Unseen {
    fn exchange(&mut self, t: f64, path: (f64, f64), held_up: (f64, f64)) {
        if (path.0 + path.1 + held_up.0 + held_up.1) / 2.0 > MAX_PATH_DELAY_NS as f64 {
            return;
        }
        self.0.push_back((t, (held_up.0 + held_up.1) / 2.0));
        while self.0.front().is_some_and(|(at, _)| t - at > 120.0) {
            self.0.pop_front();
        }
    }

    fn ns(&self) -> f64 {
        let all = self.0.iter().map(|&(_, held_up)| held_up);
        all.fold(f64::INFINITY, f64::min)
    }
}

fn run(sc: &Sc, seed: u64, as_before: bool) -> Out {
    let us = tests::port(9);
    let ns = |s: f64| (s * 1e9).round() as i64;
    let leaders = |local: i64| P0 + local + (sc.phase)(local as f64 / 1e9).round() as i64;
    let mut o = Out::default();
    let mut r = R(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut f = Follower::new(0, us);
    f.as_before = as_before;
    if sc.p2p {
        f.set_delay_mechanism(crate::peer_delay::DelayMechanism::P2P);
    }
    if sc.by_address {
        f.set_delay_contract(Some(sc.resp_log));
    }
    let header = |gm, message_type, sequence_id, log_interval| Header {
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
    let (mut unseen, mut forward, mut syncs) = (Unseen::default(), 0.0, 0u32);
    let mut short_since: Option<u32> = None;
    let mut asked: Vec<(f64, f64, f64)> = Vec::new();
    let mut last: Option<(f64, i64)> = None;
    // The playout's loop (playout.rs: OMEGA, KP, KI, SMOOTHING_S).
    let (w, h) = (std::f64::consts::TAU * 0.1, 0.01);
    let (mut pos, mut integ, mut smooth) = (0.0f64, 0.0f64, 0.0f64);
    for k in 0..(sc.secs / sc.dt) as u64 {
        let t = k as f64 * sc.dt;
        let now = ns(t);
        let gm = tests::port((sc.leader)(t));
        if k % per_s == 0 || k == 1 {
            let h = header(gm, ptp::ANNOUNCE, k as u16, 0);
            let bytes = ptp::write(&h, &Message::Announce(tests::announce(128, gm))).unwrap();
            f.handle_message(&bytes, now.max(last_rx));
        }
        let late = (sc.late)(t, true, &mut r, &mut there);
        if late >= 0.0 {
            let rx = (now + (sc.path.0 + late) as i64).max(last_rx + 1_000);
            last_rx = rx;
            let wrong = (sc.stamp)(&mut r);
            // A Sync with a wrong stamp tells as little as one held up. The
            // Delay_Reqs since the one before: as the later of the two.
            forward = late + wrong.abs();
            for (at, there, back) in asked.drain(..) {
                unseen.exchange(at, sc.path, (forward.max(there), back));
            }
            syncs += 1;
            let origin_ns = leaders(now) + wrong as i64;
            let sync = Message::Sync { origin_ns };
            let bytes = ptp::write(&header(gm, ptp::SYNC, k as u16, log), &sync).unwrap();
            f.handle_message(&bytes, rx);
            // As the service does after every message.
            f.take_measurement();
        }
        let from = now.max(last_rx);
        if sc.p2p && k % per_s == 0 {
            // A message lost is a measurement less.
            let there = (sc.late)(t, true, &mut r, &mut there);
            let back = (sc.late)(t, false, &mut r, &mut back).max(0.0);
            if there >= 0.0 {
                unseen.exchange(t, sc.path, (there, back));
                f.link_delay(from, 21_000 + ((there + back) / 2.0) as i64, 0);
            }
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
                    let h = header(gm, ptp::DELAY_RESP, sequence, sc.resp_log);
                    if !f.has_delay() {
                        // Nothing from before the lock counts.
                        unseen = Unseen::default();
                        asked.clear();
                    }
                    asked.push((t, forward, late));
                    let back_at = at + (sc.path.0 + sc.path.1 + late) as i64;
                    f.handle_message(&ptp::write(&h, &answer).unwrap(), back_at);
                    f.take_measurement();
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
            let changed = status.path_delay_change.is_some();
            if changed != o.told.last().is_some_and(|&(_, stands)| stands) {
                o.told.push((t, changed));
            }
            let doubts = status.state == LockState::Unsure;
            o.unsure += u32::from(doubts && !unsure);
            unsure = doubts;
            let Some(given) = f.clock().filter(|_| has) else {
                last = None;
                short_since = None;
                o.timeless_s += h;
                continue;
            };
            o.timed += 1;
            let e = (given.ptp_ns(at) - leaders(at)) as f64;
            let off = e.abs();
            o.last = Some((status, off));
            o.errs.push((off / 1e3) as f32);
            o.given.push((at, given));
            o.err2 += e * e;
            if off > o.worst {
                (o.worst, o.worst_at) = (off, t);
            }
            o.unsure_s += if doubts { h } else { 0.0 };
            o.unsure_right_s += if doubts && off <= 20_000.0 { h } else { 0.0 };
            if !doubts {
                o.worst_locked = o.worst_locked.max(off);
            }
            if off > 10_000.0 {
                o.over10 += h;
                o.said_locked += if doubts || off <= 20_000.0 { 0.0 } else { h };
            }
            o.covered += u64::from(off <= status.time_error_ns.unwrap_or(0) as f64);
            let short = off - status.time_error_ns.unwrap_or(0) as f64 - unseen.ns();
            if short > 20_000.0 {
                let since = *short_since.get_or_insert(syncs);
                o.short_s += h;
                o.short_run = o.short_run.max(syncs - since);
                o.short_most = o.short_most.max(short);
            } else {
                short_since = None;
            }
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
        s.short_s += o.short_s;
        s.short_run = s.short_run.max(o.short_run);
        s.short_most = s.short_most.max(o.short_most);
        s.timeless_s += o.timeless_s;
        s.unsure_right_s += o.unsure_right_s;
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
        if self.errs.is_empty() {
            return format!("no time; lost {}", self.lost);
        }
        let q = |p: f64| self.errs[((self.errs.len() - 1) as f64 * p) as usize];
        format!(
            "median {:.1} p99 {:.1} rms {:.1} worst {:.1} us @{:.0}; over 10 us {:.1} s, over 20 us and called locked {:.1} s (to {:.0} us); stated holds {:.2} %; lost {} unsure {} ({:.0} s); jump {:.1} us pitch {:.0} ppm; no time {:.1} s; off by more than stated {:.1} s, {} Syncs in a row, by {:.0} us",
            q(0.5), q(0.99), self.rms_us(), self.worst / 1e3, self.worst_at, self.over10,
            self.said_locked, self.worst_locked / 1e3,
            100.0 * self.covered as f64 / self.timed.max(1) as f64,
            self.lost, self.unsure, self.unsure_s, self.jump / 1e3, self.pitch,
            self.timeless_s, self.short_s, self.short_run, self.short_most / 1e3,
        )
    }
}

/// Ten seeds, before and after, printed.
fn both(sc: &Sc) -> (Out, Out) {
    both_of(sc, 10)
}

/// The cases of which there are many: one seed each in a debug build.
fn both_short(sc: &Sc) -> (Out, Out) {
    both_of(sc, if cfg!(debug_assertions) { 1 } else { 10 })
}

fn both_of(sc: &Sc, seeds: u64) -> (Out, Out) {
    let of = |as_before| {
        sum(&(1..=seeds)
            .map(|s| run(sc, s, as_before))
            .collect::<Vec<_>>())
    };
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
        by_address: false,
        leader: |_| 1,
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

/// Either kind of world with loads of up to 40 ms on top, one way or both, and
/// every Sync rate.
fn loaded_world(seed: u64) -> Sc {
    let mut s = if seed.is_multiple_of(2) {
        any_world(seed)
    } else {
        harder_world(seed)
    };
    let mut r = R(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    for _ in 0..9 {
        r.u();
    }
    s.name = format!("loaded world {seed}");
    s.dt = [1.0, 0.125, 0.125, 0.0625, 0.03125][(5.0 * r.u()) as usize];
    // From when, how long, how late, and which way.
    let loads: Vec<(f64, f64, f64, usize)> = (0..1 + (3.0 * r.u()) as usize)
        .map(|_| {
            let (from, lasts) = (45.0 + 150.0 * r.u(), 0.3 * 100f64.powf(r.u()));
            let late = 1e6 * 40f64.powf(r.u());
            (from, lasts, late, (3.0 * r.u()) as usize)
        })
        .collect();
    let under = s.late;
    s.late = Box::new(move |t, forward, r, state| {
        let late = under(t, forward, r, state);
        if late < 0.0 {
            return late;
        }
        let on = |&&(from, lasts, _, way): &&(f64, f64, f64, usize)| {
            (from..from + lasts).contains(&t) && (way == 2 || (way == 1) == forward)
        };
        late + loads.iter().filter(on).map(|load| load.2).sum::<f64>()
    });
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
            // Until it is 50 us off, four Syncs, late ones for a second, and the
            // wait for one more. The error stated has it from the second on.
            let row = if ppm < 0.0 { 1.0 + 5.0 * dt } else { 5.0 * dt };
            let lasts = row + 50.0 / ppm.abs();
            let most = lasts * ppm.abs() * 1e3 + 30e3;
            assert!(is.short_run <= 2, "{ppm} {dt}: {}", is.short_run);
            assert!(
                is.said_locked <= lasts + dt,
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

/// A leader that runs at the most that is followed, or faster, as one corrected
/// at 500 ppm does beside a crystal that is off the same way: the line cannot keep
/// up, for as long as that lasts. It was called locked while over 20 us off for 16
/// to 69 s. What is left is the first Syncs that show it and, where it gets its lock
/// back before the rate is at its most, a lag under what is called unsure (50 us).
#[test]
fn a_leader_too_fast_to_follow_is_not_called_locked() {
    for (ppm, dt, most) in [
        (500.0, 0.125, 15.0),
        (500.0, 1.0, 5.0),
        (700.0, 1.0, 5.0),
        (-700.0, 1.0, 5.0),
    ] {
        let phase = move |t: f64| 12e3 * t + ppm * 1e3 * (t - 60.0).clamp(0.0, 60.0);
        let name = format!("{ppm} ppm for 60 s, a Sync every {dt} s");
        let mut s = sc(name, Box::new(phase), uni(10e3));
        s.dt = dt;
        let (was, is) = both_short(&s);
        assert!(is.said_locked < most, "{}: {:.1} s", s.name, is.said_locked);
        assert_eq!(is.lost, was.lost, "{}", s.name);
        // And it is over when that is.
        let mut after = s;
        (after.from, after.secs) = (160.0, 240.0);
        let after = run(&after, 1, false);
        assert_eq!((after.unsure, after.lost), (0, 0));
        assert!(after.unsure_s == 0.0, "{:.1} s", after.unsure_s);
    }
}

/// A way that becomes longer and shorter by turns bends the line again and again.
/// That is not taken for the usual noise, and the time it draws off not called
/// locked.
#[test]
fn a_way_that_goes_to_and_fro_is_no_noise() {
    for (every_s, a_second, most_s) in [(5.0, 8.0, 0.0), (10.0, 8.0, 30.0), (5.0, 1.0, 30.0)] {
        for (low, high) in [(0.0, 1e6), (3e6, 4e6), (8e6, 9e6)] {
            let by = move |t: f64| match (t / every_s) as u64 % 2 {
                _ if t < 100.0 => 0.0,
                0 => low,
                _ => high,
            };
            let mut s = steady(
                "to and fro",
                Box::new(move |t, _, r, _| 400.0 * r.u() + by(t)),
            );
            (s.dt, s.secs) = (1.0 / a_second, 400.0);
            let o = run(&s, 1, false);
            let case = format!("{low} to {high} ns every {every_s} s, {a_second} Syncs a second");
            assert!(o.worst > 400e3, "{case}: only {:.0} ns off", o.worst);
            assert!(o.said_locked <= most_s, "{case}: {:.1} s", o.said_locked);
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
        let most = if name.starts_with("loads") { 10 } else { 1 };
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
/// that is taken, so the time is off by all of it. It is given on, and said.
#[test]
fn a_way_grown_too_long_is_said() {
    for p2p in [false, true] {
        let mut s = steady("the way grows by 12 ms", longer(100.0, 12e6));
        s.p2p = p2p;
        let (was, is) = both(&s);
        assert!(is.short_run <= SHOWN_SYNCS, "{}", is.short_run);
        assert!(is.said_locked < 2.5, "locked {:.1} s", is.said_locked);
        assert_eq!((is.lost, is.timeless_s), (was.lost, was.timeless_s));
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
        // From the third second on that it is short again.
        (s.secs, s.from) = (260.0, 163.0);
        let out = run(&s, seed, false);
        assert!(
            out.worst < 10_000.0,
            "seed {seed}: {:.0} us",
            out.worst / 1e3
        );
        assert_eq!((out.timed, out.lost), (out.looks, 0), "seed {seed}");
    }
}

/// `by` ns more one way or both, from 100 s on for `secs`.
fn loaded(name: String, ways: (bool, bool), by: f64, secs: f64, log: i8) -> Sc {
    let late = move |t: f64, forward: bool, r: &mut R, _: &mut f64| {
        let on = if forward { ways.0 } else { ways.1 };
        let now = on && (100.0..100.0 + secs).contains(&t);
        400.0 * r.u() + if now { by } else { 0.0 }
    };
    let mut s = steady(&format!("{name}, Delay_Reqs 2^{log} s"), Box::new(late));
    (s.resp_log, s.secs) = (log, 300.0);
    s
}

/// One direction busy, so that Delay_Reqs wait and Syncs do not: the Syncs show
/// that the time is right by the path delay held, and it stays, locked, however
/// long it lasts.
#[test]
fn delay_reqs_held_up_do_not_take_the_time() {
    for log in [-3, 0, 1] {
        for secs in [5.0, 20.0, 60.0] {
            let s = loaded(
                format!("{secs} s, only the way back"),
                (false, true),
                26e6,
                secs,
                log,
            );
            let (_, is) = both_short(&s);
            assert_eq!((is.lost, is.unsure), (0, 0));
            assert!(is.worst < 10_000.0, "{:.0} us", is.worst / 1e3);
        }
    }
}

/// A way that takes longer, by any amount, one way or both, for good or for a
/// time: never off by more than stated, but for half of what one direction takes
/// longer than the other for over two minutes.
#[test]
fn a_longer_way_is_never_off_by_more_than_stated() {
    let (mut worst, mut said) = (Vec::new(), 0.0f64);
    // A debug build is thirty times slower.
    let few = cfg!(debug_assertions);
    let logs: &[i8] = if few { &[0] } else { &[-3, 0, 3, 5] };
    let more: &[f64] = if few {
        &[400e3, 3e6, 15e6]
    } else {
        &[100e3, 400e3, 800e3, 3e6, 6e6, 9e6, 15e6]
    };
    for &log in logs {
        for &by in more {
            for ways in [(true, true), (true, false), (false, true)] {
                for secs in [5.0, 1e9] {
                    let name = format!("+{:.1} ms, ways {ways:?}, {secs} s", by / 1e6);
                    let mut s = loaded(name, ways, by, secs, log);
                    let mut of = vec![both_short(&s)];
                    if log == 0 {
                        s.name += ", no answers";
                        s.drop = Box::new(|t, _| t > 95.0);
                        of.push(both_short(&s));
                    }
                    for (was, is) in of {
                        assert!(is.lost <= was.lost, "{}", s.name);
                        said = said.max(is.said_locked);
                        if is.short_run > SHOWN_SYNCS {
                            worst.push((s.name.clone(), is.short_run, is.short_most));
                        }
                    }
                }
            }
        }
    }
    println!("called locked and over 20 us off for {said:.1} s at most");
    assert!(worst.is_empty(), "{worst:#?}");
}

/// Syncs late in bursts shorter than a second say nothing at any rate: a copy
/// over the network makes them so.
#[test]
fn a_short_burst_is_not_called_unsure() {
    let rates = [0.125, 1.0 / 16.0, 1.0 / 32.0, 1.0 / 64.0, 1.0 / 128.0];
    let slow = if cfg!(debug_assertions) { 3 } else { 5 };
    for &dt in &rates[..slow] {
        for (ms, us) in [(40.0, 200.0), (260.0, 100.0), (500.0, 300.0)] {
            let late = move |t: f64, forward: bool, r: &mut R, _: &mut f64| {
                let on = forward && t % 5.0 < ms / 1e3;
                5e3 * r.u() + if on { us * 1e3 } else { 0.0 }
            };
            let mut s = steady(
                &format!("{us} us for {ms} ms, a Sync every {dt} s"),
                Box::new(late),
            );
            (s.dt, s.secs) = (dt, 140.0);
            let (_, is) = both_short(&s);
            assert_eq!(is.unsure, 0, "{}", s.name);
        }
    }
}

/// A leader that wavers without end.
#[test]
fn a_wavering_leader_is_never_off_by_more_than_stated() {
    use std::f64::consts::TAU;
    let mut worst = Vec::new();
    for (ppm, per) in [
        (100.0, 20.0),
        (100.0, 60.0),
        (20.0, 60.0),
        (300.0, 40.0),
        (100.0, 6.0),
    ] {
        for (p2p, dt, log) in [
            (false, 0.125, 0),
            (true, 0.125, 0),
            (false, 0.125, 3),
            (false, 1.0, 0),
        ] {
            let phase = move |t: f64| ppm * 1e3 * per / TAU * (1.0 - (TAU * t / per).cos());
            let name =
                format!("+-{ppm} ppm every {per} s, P2P {p2p}, a Sync every {dt} s, 2^{log}");
            let mut s = sc(name, Box::new(phase), uni(400.0));
            (s.dt, s.p2p, s.resp_log) = (dt, p2p, log);
            let (was, is) = both_short(&s);
            assert!(is.lost <= was.lost, "{}", s.name);
            if is.short_run > SHOWN_SYNCS {
                worst.push((s.name.clone(), is.short_run, is.short_most));
            }
        }
    }
    assert!(worst.is_empty(), "{worst:#?}");
}

/// So many Syncs may pass before the error stated has what a leader or a network
/// just did in it.
const SHOWN_SYNCS: u32 = 4;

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
    let (mut short, mut run_most, mut said, mut none) = ([0.0; 2], (0, 0), [0.0; 2], [0.0; 2]);
    let (mut locks, mut looked) = ([0; 2], 0.0);
    let mut shorts: Vec<(u64, u32, i64)> = Vec::new();
    let from = std::env::var("ANYWAY_STREAM_WORLDS_FROM").ok();
    let from: u64 = from.and_then(|n| n.parse().ok()).unwrap_or(1);
    for seed in from..from + worlds {
        let sc = world(seed);
        let (was, is) = (run(&sc, seed, true), run(&sc, seed, false));
        all = [all[0] + was.err2, all[1] + is.err2];
        over = [over[0] + was.over10, over[1] + is.over10];
        locked = [locked[0] + was.said_locked, locked[1] + is.said_locked];
        changed += u32::from(was.err2 != is.err2);
        short = [short[0] + was.short_s, short[1] + is.short_s];
        said = [said[0] + is.unsure_s, said[1] + is.unsure_right_s];
        none = [none[0] + was.timeless_s, none[1] + is.timeless_s];
        locks = [locks[0] + was.lost, locks[1] + is.lost];
        looked += is.looks as f64 * 0.01;
        if is.short_run > run_most.0 {
            run_most = (is.short_run, seed);
        }
        if is.short_run > SHOWN_SYNCS {
            shorts.push((seed, is.short_run, (is.short_most / 1e3) as i64));
        }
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
    println!(
        "  of {looked:.0} s: off by more than stated {:.1} s, was {:.1}, {} Syncs in a row at most (seed {}); unsure {:.0} s, {:.0} s of them within 20 us; no time {:.1} s, was {:.1}; locks lost {}, was {}; longer than {SHOWN_SYNCS} Syncs in {}: {:?}",
        short[1], short[0], run_most.0, run_most.1, said[0], said[1], none[1], none[0], locks[1], locks[0],
        shorts.len(), &shorts[..shorts.len().min(40)],
    );
    // One world in some thousands: a load within seconds of a slew.
    let rare = 1 + worlds as usize / 500;
    assert!(
        lost.len() <= rare,
        "locks lost more often: (seed, before, after) {lost:?}"
    );
    assert!(
        shorts.len() <= rare,
        "off by more than stated: (seed, Syncs, us) {shorts:?}"
    );
    // In 600 worlds one of them can make 0.4 %; in 8,000 it is none.
    assert!(all[1] <= 1.005 * all[0], "the errors are larger");
    assert!(worse.len() <= most_worse, "{worse:?}");
    // A lock lost to a load of milliseconds and had again moves the time by more
    // than a playout follows unheard, before as after.
    let any = name == "loads to 40 ms";
    assert!(any || louder.iter().all(|&(.., is)| is < 800), "{louder:?}");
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
    compare(harder, "harder networks", 1 + worlds() / 500);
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

/// Ways of up to 40 ms more, one way or both.
#[test]
fn nor_are_worlds_with_long_ways() {
    compare(loaded_world, "loads to 40 ms", 1 + worlds() / 300);
}

/// A load that begins a quarter of a second after the lock, and stays. The one
/// exchange before it came beside a noisy Sync: it is all there is to go by.
#[test]
fn a_load_just_after_the_lock_is_said() {
    let out = run(&loaded_world(910_637), 910_637, false);
    assert!(out.short_run <= SHOWN_SYNCS, "{} Syncs", out.short_run);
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

/// Nor is a way that creeps past 10 ms, or was nearly that long before: never
/// called locked while more than 20 us off, nor off by more than stated.
#[test]
fn a_way_that_creeps_past_ten_ms_is_said() {
    // A debug build is thirty times slower.
    let few = cfg!(debug_assertions);
    let ways: &[(f64, f64)] = if few {
        &[(60.0, 0.0), (5.0, 9e6)]
    } else {
        &[(1.0, 0.0), (60.0, 0.0), (600.0, 0.0), (5.0, 9e6)]
    };
    for p2p in [false, true] {
        for &(secs, before) in ways {
            let late = move |t: f64, _: bool, r: &mut R, _: &mut f64| {
                400.0 * r.u() + before + (12e6 - before) * ((t - 100.0) / secs).clamp(0.0, 1.0)
            };
            let name = format!("from {} to 12 ms in {secs} s, P2P {p2p}", before / 1e6);
            let mut s = steady(&name, Box::new(late));
            (s.p2p, s.secs) = (p2p, if few { 250.0 } else { 1000.0 });
            let is = run(&s, 1, false);
            assert!(is.worst > 1e6, "{name}: the time does not go off");
            assert!(is.said_locked < 0.5, "{name}: {:.1} s", is.said_locked);
            assert!(is.short_run <= SHOWN_SYNCS, "{name}: {}", is.short_run);
        }
    }
}

/// From 100 s on so much more, ns, to the follower and from it, as `by` says.
fn way(name: &str, by: impl Fn(f64) -> (f64, f64) + Send + Sync + 'static) -> Sc {
    let late = move |t: f64, forward: bool, r: &mut R, _: &mut f64| {
        let (there, back) = by(t);
        400.0 * r.u() + if forward { there } else { back }
    };
    let mut s = steady(name, Box::new(late));
    s.secs = 400.0;
    s
}

fn from_100(there: f64, back: f64) -> impl Fn(f64) -> (f64, f64) {
    move |t| if t > 100.0 { (there, back) } else { (0.0, 0.0) }
}

/// One direction alone longer by G, for good: the time is off by G / 2, called
/// locked after two minutes, and that much is said all the while since.
#[test]
fn one_direction_longer_for_good_is_said_with_the_error_it_makes() {
    for (by, log, p2p, by_address) in [
        (19e6, 0, false, false),
        (400e3, 0, false, false),
        (400e3, -3, false, false),
        (3e6, 5, false, false),
        (400e3, 0, true, false),
        (400e3, 0, false, true),
        (3e6, 0, false, true),
    ] {
        for (there, back) in [(by, 0.0), (0.0, by)] {
            let name = format!("+{there} +{back} ns, 2^{log} s, {p2p}, {by_address}");
            let mut s = way(&name, from_100(there, back));
            (s.resp_log, s.p2p, s.by_address) = (log, p2p, by_address);
            s.secs = if log == 5 { 700.0 } else { 400.0 };
            let out = run(&s, 1, false);
            let (status, off) = out.last.unwrap();
            let change = status.path_delay_change.expect(&name);
            println!("{name}: {:?}, off {off:.0}, {change:?}", out.told);
            assert_eq!(status.state, LockState::Locked, "{name}");
            assert!((off - by / 2.0).abs() < 0.05 * by, "{name}: {off:.0}");
            let most = change.largest_error_ns() as f64;
            assert!((most - off).abs() < 5e3, "{name}: {most:.0} {off:.0}");
            assert!((change.before_ns - 21_000).abs() < 2_000, "{change:?}");
            assert_eq!(out.told.len(), 1, "{name}: {:?}", out.told);
            let changed_s = change.changed_at_ns as f64 / 1e9;
            let delay_req_s = 2.0 * f64::from(log).exp2();
            assert!(changed_s < 130.0 + delay_req_s, "{name}: {changed_s:.0} s");
            assert!(changed_s > 99.0, "{name}: {changed_s:.0} s");
            // It is there before the time is called locked again.
            let told_s = out.told[0].0;
            assert!(log > 0 || told_s < 160.0, "{name}: {told_s:.0} s");
        }
    }
}

/// Both directions alike: the time is right. The messages are the same as if one
/// alone had changed, so it is said too, as what may be.
#[test]
fn both_directions_longer_is_said_though_the_time_is_right() {
    let out = run(&way("both", from_100(200e3, 200e3)), 1, false);
    let (status, off) = out.last.unwrap();
    assert_eq!(status.state, LockState::Locked);
    assert!(off < 5e3, "{off:.0}");
    let change = status.path_delay_change.unwrap();
    assert!((change.largest_error_ns() - 200_000).abs() < 2_000);
    // And shorter.
    let shorter = |t| {
        if t > 100.0 {
            (0.0, 0.0)
        } else {
            (200e3, 200e3)
        }
    };
    let out = run(&way("both shorter", shorter), 1, false);
    let change = out.last.unwrap().0.path_delay_change.unwrap();
    assert!(change.now_ns < change.before_ns);
    assert!((change.largest_error_ns() - 200_000).abs() < 2_000);
}

/// It stands for as long as the change does, and two minutes more.
#[test]
fn a_path_delay_back_at_the_old_one_clears_it() {
    let on = |t: f64| (100.0..1000.0).contains(&t);
    let by = move |t| (if on(t) { 3e6 } else { 0.0 }, 0.0);
    let mut s = way("3 ms for 15 min", by);
    s.secs = 1300.0;
    let out = run(&s, 1, false);
    let [(from, true), (to, false)] = out.told[..] else {
        panic!("{:?}", out.told);
    };
    assert!(
        from < 160.0 && (1125.0..1170.0).contains(&to),
        "{from} {to}"
    );
    // Half the way back is not back.
    let half = |t: f64| {
        let by = if t > 400.0 { 1.5e6 } else { 3e6 };
        (if t > 100.0 { by } else { 0.0 }, 0.0)
    };
    let mut s = way("half back", half);
    s.secs = 800.0;
    let out = run(&s, 1, false);
    assert_eq!(out.told.len(), 1, "{:?}", out.told);
    let change = out.last.unwrap().0.path_delay_change.unwrap();
    assert!((change.largest_error_ns() - 750_000).abs() < 5_000);
}

/// Steps and a ramp each too small to count are measured from where it began.
#[test]
fn a_path_delay_that_grows_little_by_little_is_said() {
    for ramp in [false, true] {
        let by = move |t: f64| {
            let gone = ((t - 100.0) / 60.0).max(0.0);
            let steps = if ramp { gone } else { gone.ceil() };
            (40e3 * steps.min(10.0), 0.0)
        };
        let mut s = way("40 us a minute for 10 minutes", by);
        s.secs = 1000.0;
        let out = run(&s, 1, false);
        let (_, off) = out.last.unwrap();
        let change = out.last.unwrap().0.path_delay_change.unwrap();
        assert_eq!(out.told.len(), 1, "{:?}", out.told);
        assert!((change.before_ns - 21_000).abs() < 2_000, "{change:?}");
        assert!((change.largest_error_ns() - 200_000).abs() < 2_000);
        assert!((off - 200e3).abs() < 5e3, "{off:.0}");
    }
}

/// Another leader has a path of its own: nothing of the old one is said of it,
/// nor of the old one once that is followed again.
#[test]
fn another_leader_clears_it() {
    let mut s = way("another leader at 300 s", from_100(3e6, 0.0));
    s.leader = |t| if (300.0..500.0).contains(&t) { 2 } else { 1 };
    s.secs = 700.0;
    let out = run(&s, 1, false);
    let [(_, true), (to, false)] = out.told[..] else {
        panic!("{:?}", out.told);
    };
    assert!((300.0..320.0).contains(&to), "{to}");
    assert_eq!(out.last.unwrap().0.leader, Some(tests::port(1)));
    // The same one back after a silence is no other: it stands.
    let mut s = way("silent for 30 s", from_100(3e6, 0.0));
    let under = s.late;
    s.late = Box::new(move |t, forward, r, state| match t {
        _ if forward && (300.0..330.0).contains(&t) => -1.0,
        _ => under(t, forward, r, state),
    });
    let out = run(&s, 1, false);
    assert!(out.last.unwrap().0.path_delay_change.is_some());
    assert_eq!(out.told.len(), 1, "{:?}", out.told);
}

/// Noise, and loads that are over within a quarter of a minute, are no change.
#[test]
fn jitter_and_short_loads_change_no_path_delay() {
    let seeds = if cfg!(debug_assertions) { 1 } else { 10 };
    for n in 0..noisy().len() {
        for (log, p2p, by_address) in [
            (0, false, false),
            (-3, false, false),
            (5, false, false),
            (0, true, false),
            (0, false, true),
        ] {
            let (name, late) = noisy().swap_remove(n);
            let mut s = steady(name, late);
            (s.resp_log, s.p2p, s.by_address) = (log, p2p, by_address);
            for seed in 1..=seeds {
                let out = run(&s, seed, false);
                assert!(
                    out.told.is_empty(),
                    "{name}, 2^{log} s, {p2p}, {by_address}, seed {seed}: {:?}",
                    out.told
                );
            }
        }
    }
    for both in [false, true] {
        let by = move |t: f64| {
            let more = if t % 60.0 < 10.0 { 300e3 } else { 0.0 };
            (more, if both { more } else { 0.0 })
        };
        let out = run(&way("10 s in 60", by), 1, false);
        assert!(out.told.is_empty(), "{:?}", out.told);
    }
}

/// A path that goes to and fro by 1 ms does not make it come and go.
#[test]
fn a_path_that_goes_to_and_fro_is_said_once_at_most() {
    for (every, log, both) in [
        (5.0, -3, false),
        (5.0, 0, false),
        (10.0, -3, false),
        (10.0, -3, true),
        (30.0, -3, false),
        (30.0, 0, true),
        (100.0, 0, false),
    ] {
        let by = move |t: f64| {
            let more = if t > 100.0 && (t / every) as u64 % 2 == 1 {
                1e6
            } else {
                0.0
            };
            (more, if both { more } else { 0.0 })
        };
        let mut s = way(&format!("1 ms every {every} s"), by);
        (s.secs, s.resp_log) = (1500.0, log);
        let out = run(&s, 1, false);
        println!("{}, 2^{log} s, both {both}: {:?}", s.name, out.told);
        assert!(out.told.len() <= 1, "{}: {:?}", s.name, out.told);
    }
}

/// The leader's own clock moving is no change of the path.
#[test]
fn a_leader_that_moves_changes_no_path_delay() {
    for ppm in [185.0, -185.0, 50.0] {
        let mut s = sc("slew".into(), slewed(ppm * 1e-6, 256.0), uni(400.0));
        s.secs = 600.0;
        let out = run(&s, 1, false);
        assert!(out.told.is_empty(), "{ppm}: {:?}", out.told);
    }
    for step in [6e5, -6e5, 3e6, -3e6, 1e8] {
        let phase = move |t: f64| 12e3 * t + if t > 100.0 { step } else { 0.0 };
        let mut s = sc("step".into(), Box::new(phase), uni(400.0));
        s.secs = 400.0;
        let out = run(&s, 1, false);
        assert!(out.told.is_empty(), "{step}: {:?}", out.told);
    }
}
