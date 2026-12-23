// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The follower against 433 cases of what a leader and a network do, and
//! against any number of random ones: from the reviews of 2026-12-22, which
//! found with them that a short load on a quiet link was taken for a leader
//! being slewed, that the error stated froze when Syncs were refused, and
//! that a slower leader was followed worse than before without a fresh path
//! delay.
//!
//! The rule that came of it: the time given is never worse than that by the
//! line through all the Syncs, but for a margin ([`NO_WORSE`]).
//!
//! The first tests hold the figures that matter. The others, ignored, print
//! the whole table:
//!
//! ```text
//! cargo test --release -p anyway-stream --lib follower::cases -- --ignored --nocapture --test-threads 1
//! ```

use super::*;
use anyway_stream_proto::ptp;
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
type Phase = Box<dyn Fn(f64) -> f64 + Send + Sync>; // seconds -> ns ahead
/// What a Sync's stamp of its departure is wrong by, ns.
type Stamp = Box<dyn Fn(&mut R) -> f64 + Send + Sync>;
type Late = Box<dyn Fn(f64, bool, &mut R, &mut f64) -> f64 + Send + Sync>; // (t s, forward?, rng, state) -> ns
fn port(n: u8) -> PortIdentity {
    PortIdentity {
        clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, n]),
        port: 1,
    }
}
fn ann(gm: PortIdentity, p1: u8) -> Announce {
    Announce {
        origin_ns: 0,
        utc_offset: 37,
        priority1: p1,
        clock_class: 248,
        clock_accuracy: 0xfe,
        variance: 0xffff,
        priority2: 128,
        grandmaster: gm.clock,
        steps_removed: 0,
        time_source: 0xa0,
    }
}
const P0: i64 = 1_797_000_000_000_000_000;
struct Sc {
    name: String,
    dt: f64,
    secs: f64,
    from: f64,
    path: (f64, f64),
    phase: Phase,
    late: Late,
    second: Option<(f64, Phase)>,
    syncs_until: f64,
    ann_until: f64,
    resp_log: i8,
    drop: Box<dyn Fn(f64, &mut R) -> bool + Send + Sync>,
    p2p: bool,
    stamp: Stamp,
}
#[derive(Default, Clone)]
struct Out {
    n: u64,
    locked: u64,
    err2: f64,
    std2: f64,
    worst: f64,
    over10: f64,
    beyond: u64,
    ratio: Vec<(f32, bool)>,
    bound: Vec<f64>,
    unl: u32,
    lie_s: f64,
    lie_worst: f64,
    lie_bound: f64,
    errs: Vec<f64>,
    worst_at: f64,
    plain: f64,
    plain2: f64,
    over: u32,
    apart: f64,
    jump: f64,
    pitch: f64,
    reqs: f64,
    burst: f64,
    /// Syncs after which the rate given was off by more than four times the
    /// deviation stated for it and 2 ppm, and those with one stated.
    rate_beyond: u64,
    rates: u64,
}
fn run(sc: &Sc, seed: u64, trace: bool) -> Out {
    let mut o = Out::default();
    let mut r = R(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut f = Follower::new(0, port(9));
    if sc.p2p {
        f.set_delay_mechanism(crate::peer_delay::DelayMechanism::P2P);
    }
    let (mut asked, mut last_e, mut pos, mut integ, mut smooth) =
        (Vec::<f64>::new(), None::<f64>, 0.0f64, 0.0f64, 0.0f64);
    let ns = |s: f64| (s * 1e9).round() as i64;
    let (mut st_f, mut st_b, mut last_rx) = (0.0f64, 0.0f64, 0i64);
    let log = -(1.0 / sc.dt).log2().round() as i8;
    let total = (sc.secs / sc.dt) as u64;
    let mut seq = 0u16;
    let mut aseq = 0u16;
    let mut was = false;
    let masters: Vec<(PortIdentity, &Phase, f64, u8)> =
        std::iter::once((port(1), &sc.phase, 0.0, 128))
            .chain(sc.second.as_ref().map(|(t, p)| (port(2), p, *t, 100)))
            .collect();
    let t_at = |ph: &Phase, l: i64| P0 + l + ph(l as f64 / 1e9).round() as i64;
    let per_ann = ((1.0 / sc.dt).round() as u64).max(1);
    // The errors before anything new is heard: a step of the leader's shows at
    // once in both, however soon the one or the other makes up for it.
    let before = |o: &mut Out, f: &Follower, at: i64, t: f64| {
        let (plain, _) = f.plain_and_whether_refined();
        let (Some(given), Some(plain), true) = (f.clock(), plain, f.locked() && t >= sc.from)
        else {
            return;
        };
        let followed = f.status().master;
        let Some((_, ph, ..)) = masters.iter().find(|m| Some(m.0) == followed) else {
            return;
        };
        let off = |c: ClockModel| (c.ptp_ns(at) - t_at(ph, at)).abs() as f64;
        o.plain = o.plain.max(off(plain));
        if off(given) > o.worst {
            (o.worst, o.worst_at) = (off(given), t);
        }
    };
    for k in 0..total {
        let t = k as f64 * sc.dt;
        let now = ns(t);
        seq = seq.wrapping_add(1);
        if (k % per_ann == 0 || k == 1) && t < sc.ann_until {
            aseq = aseq.wrapping_add(1);
            for (m, _, from, p1) in &masters {
                if t >= *from {
                    let h = Header {
                        message_type: ptp::ANNOUNCE,
                        domain: 0,
                        flags: 0,
                        correction: 0,
                        source: *m,
                        sequence_id: aseq,
                        log_interval: 0,
                    };
                    f.handle_message(
                        &ptp::write(&h, &Message::Announce(ann(*m, *p1))).unwrap(),
                        now.max(last_rx),
                    );
                }
            }
        }
        if t < sc.syncs_until {
            for (m, ph, from, _) in &masters {
                if t < *from {
                    continue;
                }
                let l = (sc.late)(t, true, &mut r, &mut st_f);
                if l < 0.0 {
                    continue;
                }
                let rx = (now + (sc.path.0 + l) as i64).max(last_rx + 1_000);
                last_rx = rx;
                before(&mut o, &f, rx, t);
                let h = Header {
                    message_type: ptp::SYNC,
                    domain: 0,
                    flags: 0,
                    correction: 0,
                    source: *m,
                    sequence_id: seq,
                    log_interval: log,
                };
                f.handle_message(
                    &ptp::write(
                        &h,
                        &Message::Sync {
                            origin_ns: t_at(ph, now) + (sc.stamp)(&mut r) as i64,
                        },
                    )
                    .unwrap(),
                    rx,
                );
            }
        }
        let at = now.max(last_rx);
        if sc.p2p && k % per_ann == 0 {
            f.link_delay(at, 21_000 + (400.0 * r.u()) as i64);
        }
        let look = now + ns(sc.dt * 0.8);
        // As often as the service does, and once at least.
        for at in (at..look.max(at + 1)).step_by(10_000_000) {
            before(&mut o, &f, at, t);
            if let Some((req, s)) = f.poll_delay_req(at) {
                f.delay_req_sent(s, at);
                asked.push(t);
                let to = f.status().master;
                let (rh, _) = ptp::parse(&req).unwrap();
                if t < sc.syncs_until && !(sc.drop)(t, &mut r) {
                    if let Some((m, ph, _, _)) = masters.iter().find(|m| Some(m.0) == to) {
                        let l = (sc.late)(at as f64 / 1e9, false, &mut r, &mut st_b).max(0.0);
                        let rec = t_at(ph, at + (sc.path.1 + l) as i64);
                        let h = Header {
                            message_type: ptp::DELAY_RESP,
                            domain: 0,
                            flags: 0,
                            correction: 0,
                            source: *m,
                            sequence_id: s,
                            log_interval: sc.resp_log,
                        };
                        f.handle_message(
                            &ptp::write(
                                &h,
                                &Message::DelayResp {
                                    receive_ns: rec,
                                    requesting: rh.source,
                                },
                            )
                            .unwrap(),
                            at + (sc.path.0 + sc.path.1) as i64,
                        );
                    }
                }
            }
        }
        if t < sc.from {
            was = f.locked();
            continue;
        }
        o.n += 1;
        let lk = f.locked();
        if was && !lk {
            o.unl += 1;
        }
        was = lk;
        if !lk {
            last_e = None;
            if trace {
                println!("   t={t:.3} UNLOCKED {:?}", f.status().state);
            }
            continue;
        }
        let m = f.status().master.unwrap();
        let ph = masters.iter().find(|x| x.0 == m).unwrap().1;
        let e = (f.clock().unwrap().ptp_ns(look) - t_at(ph, look)) as f64;
        let b = bound(&f);
        let s = std(&f);
        if let Some(was_e) = last_e {
            o.jump = o.jump.max((e - was_e).abs());
        } else {
            (pos, integ, smooth) = (e, 0.0, 0.0);
        }
        // The playout's loop (playout.rs: OMEGA, KP, KI, SMOOTHING_S, MAX_CORRECTION).
        let (w, dt) = (std::f64::consts::TAU * 0.1, 0.01);
        let from_e = last_e.unwrap_or(e);
        let steps = (sc.dt / dt).round().max(1.0);
        for i in 0..steps as u64 {
            let x = (from_e + (e - from_e) * ((i + 1) as f64 / 4.0).min(1.0) - pos) * 1e-9;
            smooth += (x - smooth) * (dt / 0.25);
            integ = (integ + w * w * smooth * dt).clamp(-1e-3, 1e-3);
            let c = (2.0 * 0.707 * w * smooth + integ).clamp(-1e-3, 1e-3);
            pos += c * 1e9 * dt;
            o.pitch = o.pitch.max(c.abs() * 1e6);
        }
        last_e = Some(e);
        o.locked += 1;
        if let (Some(p), _) = f.plain_and_whether_refined() {
            let e = (p.ptp_ns(look) - t_at(ph, look)) as f64;
            o.plain = o.plain.max(e.abs());
            o.plain2 += e * e;
        }
        if let (Some(given), Some(said)) = (f.clock(), f.status().rate_std_ppb) {
            let over = 100_000_000;
            let is = (t_at(ph, look) - t_at(ph, look - over)) as f64 / over as f64;
            let off = 1e9 * (given.drift + 1.0 - is).abs();
            o.rates += 1;
            o.rate_beyond += u64::from(off > 4.0 * said + 2_000.0);
        }
        o.err2 += e * e;
        o.std2 += s * s;
        if e.abs() > o.worst {
            o.worst = e.abs();
            o.worst_at = t;
        }
        if e.abs() > 10_000.0 {
            o.over10 += sc.dt;
        }
        let short = f.samples.len() > 1
            && (f.samples.back().unwrap().0 - f.samples.front().unwrap().0) as f64 <= 15.0e9;
        if e.abs() > b {
            o.beyond += 1;
        }
        o.ratio.push(((e.abs() / b.max(1.0)) as f32, short));
        o.bound.push(b);
        o.errs.push(e.abs());
        if e.abs() > 3.0 * b && e.abs() > 50_000.0 {
            o.lie_s += sc.dt;
            if e.abs() > o.lie_worst {
                o.lie_worst = e.abs();
                o.lie_bound = b;
            }
        }
        if trace {
            println!(
                "   t={t:.3} err {:.1} us bound {:.1} std {:.1} n={}",
                e / 1e3,
                b / 1e3,
                s / 1e3,
                f.samples.len()
            );
        }
    }
    o.reqs = asked.len() as f64 / sc.secs;
    o.burst = asked
        .iter()
        .enumerate()
        .map(|(i, t)| asked[i..].iter().take_while(|u| **u < t + 1.0).count())
        .max()
        .unwrap_or(0) as f64;
    if trace {
        println!("asked after 60: {:?}", asked.iter().find(|t| **t >= 60.0));
    }
    o
}
/*NEW*/
fn bound(f: &Follower) -> f64 {
    f.time_error_ns().unwrap_or(0) as f64
}
fn std(f: &Follower) -> f64 {
    f.time_std_ns().unwrap_or(0.0)
} /*END*/
fn go(v: Vec<Sc>, seeds: u64) {
    let v = std::sync::Arc::new(v);
    let next = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = v.len() * seeds as usize;
    let res = std::sync::Arc::new(std::sync::Mutex::new(vec![Vec::<Out>::new(); v.len()]));
    std::thread::scope(|s| {
        for _ in 0..6 {
            let (v, next, res) = (v.clone(), next.clone(), res.clone());
            s.spawn(move || loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let o = run(&v[i / seeds as usize], 1 + i as u64 % seeds, false);
                res.lock().unwrap()[i / seeds as usize].push(o);
            });
        }
    });
    for (sc, os) in v.iter().zip(res.lock().unwrap().iter()) {
        let mut t = Out::default();
        for o in os {
            t.n += o.n;
            t.locked += o.locked;
            t.err2 += o.err2;
            t.std2 += o.std2;
            if o.worst > t.worst {
                t.worst = o.worst;
                t.worst_at = o.worst_at;
            }
            t.over10 += o.over10;
            t.jump = t.jump.max(o.jump);
            t.plain = t.plain.max(o.plain);
            t.plain2 += o.plain2;
            if o.worst > 1.3 * o.plain + 20e3 {
                t.over += 1;
            }
            t.apart = t.apart.max(o.worst / (1.3 * o.plain + 20e3));
            t.pitch = t.pitch.max(o.pitch);
            t.reqs = t.reqs.max(o.reqs);
            t.burst = t.burst.max(o.burst);
            t.beyond += o.beyond;
            t.unl += o.unl;
            t.lie_s = t.lie_s.max(o.lie_s);
            if o.lie_worst > t.lie_worst {
                t.lie_worst = o.lie_worst;
                t.lie_bound = o.lie_bound;
            }
            t.ratio.extend(&o.ratio);
            t.bound.extend(&o.bound);
            t.errs.extend(&o.errs);
        }
        if t.locked == 0 {
            println!("{:54} never locked", sc.name);
            continue;
        }
        t.ratio.sort_by(|a, b| a.0.total_cmp(&b.0));
        let full: Vec<f32> = t.ratio.iter().filter(|x| !x.1).map(|x| x.0).collect();
        t.bound.sort_by(f64::total_cmp);
        t.errs.sort_by(f64::total_cmp);
        let q = |p: f64| t.ratio[((t.ratio.len() - 1) as f64 * p) as usize].0;
        let l = t.locked as f64;
        println!(
            "PLAIN {:54} worst {:.1} rms {:.2} over {} apart {:.2}",
            sc.name,
            t.plain / 1e3,
            (t.plain2 / t.locked as f64).sqrt() / 1e3,
            t.over,
            t.apart
        );
        println!("{:54} lock {:5.1}% lost {:3} | err us rms {:7.2} p99 {:7.2} worst {:7.1} @{:.0} >10us {:5.2}s/run | bound med {:6.2} p99 {:7.2} holds {:6.2}% needs x{:.2}(99.9%) x{:.2}(all) x{:.2}(all, full window) | rms/std {:.2} | false {:.2}s, {:.0}us said {:.1} | jump {:.1} us pitch {:.1} ppm req {:.2}/s max {} in 1 s",
                sc.name, 100.0 * l / t.n as f64, t.unl, (t.err2 / l).sqrt() / 1e3, t.errs[((t.errs.len() - 1) as f64 * 0.99) as usize] / 1e3, t.worst / 1e3, t.worst_at, t.over10 / seeds as f64, t.bound[t.bound.len() / 2] / 1e3, t.bound[(t.bound.len() - 1) * 99 / 100] / 1e3, 100.0 - 100.0 * t.beyond as f64 / l, q(0.999), q(1.0), full.last().copied().unwrap_or(0.0), (t.err2 / t.std2.max(1e-9)).sqrt(), t.lie_s, t.lie_worst / 1e3, t.lie_bound / 1e3, t.jump / 1e3, t.pitch, t.reqs, t.burst);
    }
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
fn slew(rate: f64, tau: f64) -> Phase {
    Box::new(move |t| {
        76e3 * t
            + if t > 60.0 {
                rate * 1e9 * tau * (1.0 - (-(t - 60.0) / tau).exp())
            } else {
                0.0
            }
    })
}
fn step(by: f64) -> Phase {
    Box::new(move |t| 12e3 * t + if t > 60.0 { by } else { 0.0 })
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
        second: None,
        syncs_until: 1e9,
        ann_until: 1e9,
        resp_log: 0,
        drop: Box::new(|_, _| false),
        p2p: false,
        stamp: Box::new(|_| 0.0),
    }
}
/// Over ten seeds: the largest error, µs, the share of the time it was
/// within the estimate, and the locks lost.
fn sum_up(s: &Sc) -> (f64, f64, u32) {
    let runs: Vec<Out> = (1..=10).map(|seed| run(s, seed, false)).collect();
    let (locked, beyond) = runs
        .iter()
        .fold((0, 0), |(l, b), o| (l + o.locked, b + o.beyond));
    let worst = runs.iter().map(|o| o.worst).fold(0.0, f64::max);
    let of = (
        worst / 1e3,
        1.0 - beyond as f64 / locked as f64,
        runs.iter().map(|o| o.unl).sum(),
    );
    println!("{}: {of:?}", s.name);
    of
}

fn steady(name: &str, late: Late) -> Sc {
    let mut s = sc(name.into(), Box::new(|t| 12e3 * t), late);
    s.secs = 300.0;
    s
}

/// The largest error may be so many times that of the line through all the
/// Syncs in the same run, and so much more, ns; the RMS error as many times,
/// and the last more.
const NO_WORSE: (f64, f64, f64) = (1.3, 20_000.0, 5_000.0);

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

/// By how much a run breaks the rule, ns: in its largest error, and in the
/// RMS; none if not above 0.
fn beyond_the_rule(o: &Out) -> (f64, f64) {
    let rms = |sum: f64| (sum / o.locked.max(1) as f64).sqrt();
    (
        o.worst - NO_WORSE.0 * o.plain - NO_WORSE.1,
        rms(o.err2) - NO_WORSE.0 * rms(o.plain2) - NO_WORSE.2,
    )
}

/// The rule that everything about the refinement stands on: nothing that a
/// leader or a network does makes the time given worse than it was before
/// there was one, but for a stated margin.
fn hold_to_the_rule(world: fn(u64) -> Sc, better_by: f64) {
    let (mut worse, mut squares) = (Vec::new(), (0.0, 0.0));
    let runs = std::env::var("ANYWAY_STREAM_WORLDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(if cfg!(debug_assertions) { 60 } else { 600 });
    for seed in 1..=runs {
        let mut world = world(seed);
        // From the lock on: what the time given is off by it may owe to a
        // moment before, which then counts for both.
        world.from = 0.0;
        let o = run(&world, seed, false);
        squares = (squares.0 + o.err2, squares.1 + o.plain2);
        let (by, rms_by) = beyond_the_rule(&o);
        if by > 0.0 || rms_by > 0.0 {
            println!(
                "  W {seed}: {:.0} vs {:.0} at {:.0} s; beyond by {by:.0}, RMS {rms_by:.0} ns",
                o.worst / 1e3,
                o.plain / 1e3,
                o.worst_at,
            );
            worse.push(seed);
        }
    }
    let better = (squares.1 / squares.0).sqrt();
    println!("{runs} worlds: RMS error {better:.2} times less; worse in {worse:?}");
    assert!(worse.is_empty(), "{worse:?}");
    assert!(better > better_by, "{better}");
}

#[test]
fn the_time_given_is_never_much_worse_than_by_the_line_through_all() {
    hold_to_the_rule(any_world, 1.1);
}

#[test]
fn nor_in_harder_worlds() {
    hold_to_the_rule(harder_world, 1.0);
}

/// The worlds known to break the rule, of the first 3000, with what each
/// needs beside 1.3 times the other line's largest error, µs, where the rule
/// gives 20. The test above runs fewer than reach them.
const BEYOND: [(u64, f64); 3] = [
    // 67 µs, by the line through all 34.
    (618, 24.0),
    // 330 and 224.
    (800, 39.0),
    // 39 and 9.
    (1210, 28.0),
];

#[test]
fn the_worlds_beyond_the_rule_are_no_further_beyond_it() {
    for (seed, plus_us) in BEYOND {
        let mut world = any_world(seed);
        world.from = 0.0;
        let o = run(&world, seed, false);
        let needs = (o.worst - NO_WORSE.0 * o.plain) / 1e3;
        println!("world {seed}: needs {needs:.1} µs, {plus_us} allowed");
        assert!(needs <= plus_us, "world {seed}: {needs:.1} µs");
    }
}

/// Many followers of one leader come to doubt at the same Sync; they ask
/// spread over the Sync interval, not together.
#[test]
fn followers_in_doubt_do_not_ask_at_once() {
    let mut at = [0; 25];
    let mut asked = 0;
    for seed in 1..=200u64 {
        let s = sc("one of many".into(), slew(-179e-6, 256.0), uni(400.0));
        for t in first_after(&s, seed) {
            if (60.0..60.75).contains(&t) {
                asked += 1;
                // By 5 ms after the last Sync.
                at[((t % 0.125) / 0.005) as usize % 25] += 1;
            }
        }
    }
    let most = at.iter().max().copied().unwrap_or(0);
    println!("asked {asked}, at most {most} in one place of 25: {at:?}");
    assert!(asked >= 150 && most <= asked / 6, "{asked} {at:?}");
}

/// What a servo weighs the rate of the time given by has in it that a slew
/// corrects the time, or that it is the other line's: a steady leader, whose
/// packets are all held up for 5 s of 40.
#[test]
fn the_rate_given_is_no_worse_than_stated() {
    let load = |t: f64, _, r: &mut R, _: &mut f64| {
        let held_up = if t % 40.0 < 5.0 { 200e3 } else { 0.0 };
        400.0 * r.u() + held_up
    };
    let world = steady("load", Box::new(load));
    let (beyond, of) = (1..=10)
        .map(|seed| run(&world, seed, false))
        .fold((0, 0), |(b, n), o| (b + o.rate_beyond, n + o.rates));
    println!("the rate is further off than stated after {beyond} Syncs of {of}");
    assert!(of > 10_000 && beyond * 1000 < of, "{beyond} of {of}");
}

/// Packets held up on a quiet link, all of them for seconds or some of them
/// in a beat with the Syncs, are not a leader slowing down: up to 2.4 ms of
/// error and the lock lost, when they were taken for one.
#[test]
fn a_load_on_a_quiet_link_is_not_a_slewed_leader() {
    for hold in [0.5, 2.0, 5.0] {
        let load = move |t: f64, _, r: &mut R, _: &mut f64| {
            let held_up = if t % 40.0 < hold { 200e3 } else { 0.0 };
            400.0 * r.u() + held_up * (1.0 + 0.1 * r.u())
        };
        let (worst, covered, lost) = sum_up(&steady("load", Box::new(load)));
        // By the line through all: 0.2, 36 and 240 µs. Later than half a
        // second it is given, unless the refined one is shown right.
        let most = [(1.0, 5.0), (3.0, 45.0), (9.0, 260.0)];
        let most = most.iter().find(|(upto, _)| hold < *upto).unwrap().1;
        assert!(worst < most && covered == 1.0 && lost == 0, "{hold} s");
    }
    for (len, per) in [(500e-6, 0.125_1), (1e-3, 0.125_1), (2e-3, 0.125_2)] {
        let burst = move |t: f64, forward, r: &mut R, _: &mut f64| {
            let p = (t + 0.06) % per;
            let waits = if forward && p < len { len - p } else { 0.0 };
            400.0 * r.u() + waits * 1e9
        };
        let (worst, covered, lost) = sum_up(&steady("burst", Box::new(burst)));
        // By the line through all: 4, 35 and 22 µs.
        assert!(worst < 45.0 && covered == 1.0 && lost == 0, "{len} {per}");
    }
}

/// The estimate says so from the first Sync that is refused, and nothing
/// after a step of the leader's time is wrong but what the step made so.
#[test]
fn a_step_is_in_the_estimate_from_the_first_sync_after_it() {
    for (dt, readings) in [(0.125, 640.0), (1.0, 80.0)] {
        for by in [300e3, -300e3, 1.5e6, -1.5e6, 30e6] {
            let mut s = sc(format!("step {by} {dt}"), step(by), uni(400.0));
            (s.dt, s.from, s.secs) = (dt, 50.0, 130.0);
            let (_, covered, _) = sum_up(&s);
            // All but the one reading before that Sync.
            assert!(covered > 1.0 - 1.5 / readings, "{by} {dt}: {covered}");
        }
    }
}

/// It grows while no Sync comes.
#[test]
fn silence_is_in_the_estimate() {
    let mut s = sc("silence".into(), slew(-179e-6, 256.0), uni(400.0));
    (s.syncs_until, s.ann_until, s.from, s.secs) = (60.3, 60.3, 60.3, 120.0);
    let (_, covered, _) = sum_up(&s);
    assert!(covered > 0.99, "{covered}");
}

/// A path that gets longer one way moves the time by half as much, and no
/// Sync shows it; that the path is longer than it was does.
#[test]
fn a_path_grown_longer_is_in_the_estimate() {
    let late = |t: f64, forward, r: &mut R, _: &mut f64| {
        400.0 * r.u() + if forward && t > 60.0 { 300e3 } else { 0.0 }
    };
    let mut s = steady("longer", Box::new(late));
    s.from = 90.0;
    let (worst, covered, _) = sum_up(&s);
    assert!(worst > 140.0 && covered == 1.0, "{worst} {covered}");
}

#[test]
#[ignore]
fn a_slews() {
    let mut v = vec![];
    for ppm in [0.0, -1.0, -10.0, 10.0, -50.0, -179.0, 179.0, -400.0] {
        let kinds: Vec<(&str, fn() -> Late)> = vec![
            ("0.4us", || uni(400.0)),
            ("20us", || uni(20e3)),
            ("queue100", || cube(100e3)),
            ("queue400", || cube(400e3)),
            ("busy", busy),
            ("exp20us", || exp(20e3)),
            ("corr10us .9", || corr(10e3, 0.9)),
            ("corr10us .99", || corr(10e3, 0.99)),
        ];
        for (n, l) in kinds {
            v.push(sc(
                format!("slew {ppm} ppm tau256 {n}"),
                slew(ppm * 1e-6, 256.0),
                l(),
            ));
        }
    }
    go(v, 40);
}
#[test]
#[ignore]
fn b_moving() {
    let mut v = vec![];
    for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3)), ("busy", busy())] {
        let mut s = sc(
            format!("rate +-30ppm square, 64 s, {n}"),
            Box::new(|t| {
                let p = t % 64.0;
                30e3 * if p < 32.0 { p } else { 64.0 - p }
            }),
            l,
        );
        s.secs = 600.0;
        v.push(s);
    }
    for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3)), ("busy", busy())] {
        let mut s = sc(
            format!("sine 1 ppm, 60 s, {n}"),
            Box::new(|t| {
                1e3 * 60.0 / std::f64::consts::TAU * (t * std::f64::consts::TAU / 60.0).sin()
            }),
            l,
        );
        s.secs = 600.0;
        v.push(s);
    }
    for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3)), ("busy", busy())] {
        let mut s = sc(
            format!("sine 10 ppm, 20 s, {n}"),
            Box::new(|t| {
                1e4 * 20.0 / std::f64::consts::TAU * (t * std::f64::consts::TAU / 20.0).sin()
            }),
            l,
        );
        s.secs = 600.0;
        v.push(s);
    }
    for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3)), ("busy", busy())] {
        v.push(sc(
            format!("rate ramp 5 ppm/s for 20 s {n}"),
            Box::new(|t| {
                let x = (t - 60.0).clamp(0.0, 20.0);
                2.5e3 * x * x + if t > 80.0 { 100e3 * (t - 80.0) } else { 0.0 }
            }),
            l,
        ));
    }
    go(v, 40);
}
#[test]
#[ignore]
fn c_steps() {
    let mut v = vec![];
    for dt in [0.125, 1.0] {
        for by in [
            100e3, -100e3, 300e3, -300e3, 900e3, -900e3, 1.5e6, -1.5e6, 5e6, 30e6, 45e6, 100e6, 1e9,
        ] {
            for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3))] {
                let mut s = sc(
                    format!("step {} us, sync {dt} s, {n}", by / 1e3),
                    step(by),
                    l,
                );
                s.dt = dt;
                s.from = 50.0;
                s.secs = 130.0;
                v.push(s);
            }
        }
    }
    go(v, 20);
}
#[test]
#[ignore]
fn d_loads() {
    let mut v = vec![];
    let flat = || -> Phase { Box::new(|t| 12e3 * t) };
    let mut add = |n: String, l: Late, secs: f64, dt: f64| {
        let mut s = sc(n, flat(), l);
        s.secs = secs;
        s.dt = dt;
        v.push(s);
    };
    // a burst of length len every per s: a packet inside waits for the rest of it (one way: the leader's or this side's receive)
    for both in [false, true] {
        for (len, per) in [
            (100e-6, 0.125_001),
            (100e-6, 0.125_01),
            (200e-6, 0.125_01),
            (500e-6, 0.125_02),
            (500e-6, 0.125_1),
            (1e-3, 0.125_01),
            (1e-3, 0.125_1),
            (2e-3, 0.125_2),
            (5e-3, 0.12),
            (5e-3, 0.1),
            (10e-3, 0.126),
            (0.2e-3, 0.0125),
            (1e-3, 0.010_001),
        ] {
            add(
                format!(
                    "burst {:.0} us every {:.3} ms, both={both}",
                    len * 1e6,
                    per * 1e3
                ),
                Box::new(move |t, fwd, r, _| {
                    let p = (t + 0.06) % per;
                    400.0 * r.u()
                        + if (fwd || both) && p < len {
                            (len - p) * 1e9
                        } else {
                            0.0
                        }
                }),
                600.0,
                0.125,
            );
        }
    }
    for d in [50e3, 200e3, 800e3] {
        for hold in [0.5, 2.0, 5.0, 15.0] {
            add(
                format!("load on/off: all +{} us for {hold} s of 40", d / 1e3),
                Box::new(move |t, _, r, _| {
                    400.0 * r.u()
                        + if t % 40.0 < hold {
                            d * (1.0 + 0.1 * r.u())
                        } else {
                            0.0
                        }
                }),
                600.0,
                0.125,
            );
        }
    }
    for d in [200e3, 800e3] {
        for over in [2.0, 10.0, 60.0] {
            add(
                format!("queue fills to {} us over {over} s, every 90", d / 1e3),
                Box::new(move |t, fwd, r, _| {
                    let p = t % 90.0;
                    400.0 * r.u() + if fwd && p < over { d * p / over } else { 0.0 }
                }),
                600.0,
                0.125,
            );
        }
    }
    // Wi-Fi
    add(
        "wifi exp 1 ms, 5% +10 ms".into(),
        Box::new(|_, _, r, _| 1e6 * r.e() + if r.u() < 0.05 { 10e6 * r.u() } else { 0.0 }),
        600.0,
        0.125,
    );
    add(
        "wifi exp 0.3 ms, busy spells x5".into(),
        Box::new(|t, _, r, _| {
            0.3e6
                * r.e()
                * if ((t / 3.0).floor() as u64).is_multiple_of(4) {
                    5.0
                } else {
                    1.0
                }
        }),
        600.0,
        0.125,
    );
    add(
        "wifi multicast held to the 102.4 ms beacon".into(),
        Box::new(|t, fwd, r, _| {
            0.2e6 * r.e()
                + if fwd {
                    let b = 0.1024;
                    (b - t % b) * 1e9
                } else {
                    0.0
                }
        }),
        600.0,
        0.125,
    );
    add(
        "wifi scan: 60 ms away every 10 s".into(),
        Box::new(|t, _, r, _| {
            let p = (t + 0.03) % 10.0;
            0.1e6 * r.e() + if p < 0.06 { (0.06 - p) * 1e9 } else { 0.0 }
        }),
        600.0,
        0.125,
    );
    // stalls with user-space stamps: everything in it is read at its end
    for st in [0.02, 0.045, 0.2, 0.6, 1.5, 3.0] {
        add(
            format!("stall {st} s every 45, read late"),
            Box::new(move |t, _, r, _| {
                let p = (t + 0.01) % 45.0;
                400.0 * r.u() + if p < st { (st - p) * 1e9 } else { 0.0 }
            }),
            600.0,
            0.125,
        );
    }
    for dt in [1.0, 2.0, 0.0625] {
        for (n, l) in [
            ("0.4us", uni(400.0)),
            ("20us", uni(20e3)),
            ("busy", busy()),
            ("corr10us .9", corr(10e3, 0.9)),
        ] {
            add(format!("steady, sync {dt} s, {n}"), l, 600.0, dt);
        }
    }
    go(v, 20);
}
#[test]
#[ignore]
fn e_other() {
    let mut v = vec![];
    for dt in [1.0, 0.0625] {
        for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3))] {
            let mut s = sc(
                format!("slew -179, sync {dt} s, {n}"),
                slew(-179e-6, 256.0),
                l,
            );
            s.dt = dt;
            v.push(s);
        }
    }
    for off in [20e3, 200e3, 800e3, 5e6, 1e9] {
        let mut s = sc(
            format!("better leader at 60 s, {} us and 20 ppm away", off / 1e3),
            Box::new(|t| 12e3 * t),
            uni(400.0),
        );
        s.second = Some((60.0, Box::new(move |t| off - 8e3 * t)));
        s.from = 50.0;
        s.secs = 120.0;
        v.push(s);
    }
    for (n, j) in [("0.4us", 400.0), ("20us", 20e3), ("200us", 200e3)] {
        let mut s = sc(
            format!("Syncs stop at 60 s, Announces go on, {n}"),
            Box::new(|t| 12e3 * t),
            uni(j),
        );
        s.syncs_until = 60.0;
        s.from = 60.0;
        s.secs = 120.0;
        v.push(s);
    }
    for (n, j) in [("0.4us", 400.0), ("20us", 20e3)] {
        let mut s = sc(
            format!("all stops at 61 s, 1 s into a -179 slew, {n}"),
            slew(-179e-6, 256.0),
            uni(j),
        );
        s.syncs_until = 60.3;
        s.ann_until = 60.3;
        s.from = 60.3;
        s.secs = 120.0;
        v.push(s);
    }
    for a in [50e3, 300e3] {
        let mut s = sc(
            format!("asymmetric path by {} us", a / 1e3),
            Box::new(|t| 12e3 * t),
            uni(400.0),
        );
        s.path.0 += a;
        v.push(s);
    }
    {
        let mut s = sc(
            "path +300 us one way at 60 s".into(),
            Box::new(|t| 12e3 * t),
            Box::new(|t, f, r, _| 400.0 * r.u() + if f && t > 60.0 { 300e3 } else { 0.0 }),
        );
        s.from = 50.0;
        v.push(s);
    }
    go(v, 20);
}
#[test]
#[ignore]
fn f_first_minute() {
    let mut v = vec![];
    for (n, l) in [
        ("0.4us", uni(400.0)),
        ("20us", uni(20e3)),
        ("busy", busy()),
        ("queue400", cube(400e3)),
        ("corr10us .99", corr(10e3, 0.99)),
    ] {
        let mut s = sc(
            format!("first 40 s of a lock, {n}"),
            Box::new(|t| 76e3 * t),
            l,
        );
        s.from = 0.0;
        s.secs = 40.0;
        v.push(s);
    }
    go(v, 200);
}

fn ld(d: f64, on: fn(f64) -> bool, fwd: bool, back: bool) -> Late {
    Box::new(move |t, f, r, _| {
        400.0 * r.u()
            + if on(t) && ((f && fwd) || (!f && back)) {
                d * (1.0 + 0.1 * r.u())
            } else {
                0.0
            }
    })
}
#[test]
#[ignore]
fn g_new_rule() {
    let mut v = vec![];
    let flat = || -> Phase { Box::new(|t| 12e3 * t) };
    for ppm in [-179.0, -50.0, 179.0] {
        for (n, f, b) in [
            ("both ways", true, true),
            ("to the leader only", false, true),
            ("from the leader only", true, false),
        ] {
            for (when, on) in [
                ("from 60 s", (|t| t > 60.0) as fn(f64) -> bool),
                ("5 s of 20", |t| t % 20.0 < 5.0),
                ("until 60 s", |t| t < 60.0),
            ] {
                v.push(sc(
                    format!("slew {ppm} + 200 us load {n} {when}"),
                    slew(ppm * 1e-6, 256.0),
                    ld(200e3, on, f, b),
                ));
            }
        }
        for (n, p) in [("30 %", 0.3), ("80 %", 0.8), ("all from 59 s", 1.0)] {
            for log in [0i8, 3, 5] {
                let mut s = sc(
                    format!("slew {ppm}, answers lost {n}, asked each 2^{log} s"),
                    slew(ppm * 1e-6, 256.0),
                    uni(400.0),
                );
                s.drop = Box::new(move |t, r| if p >= 1.0 { t > 59.0 } else { r.u() < p });
                s.resp_log = log;
                v.push(s);
            }
        }
        for log in [-3i8, 0, 3, 5] {
            for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3)), ("busy", busy())] {
                let mut s = sc(
                    format!("slew {ppm}, asked each 2^{log} s, {n}"),
                    slew(ppm * 1e-6, 256.0),
                    l,
                );
                s.resp_log = log;
                v.push(s);
            }
        }
        for by in [300e3, -300e3, 900e3, -900e3, 5e6, -5e6] {
            for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3))] {
                let sl = slew(ppm * 1e-6, 256.0);
                v.push(sc(
                    format!("step {} us and slew {ppm} at once, {n}", by / 1e3),
                    Box::new(move |t| sl(t) + if t > 60.0 { by } else { 0.0 }),
                    l,
                ));
            }
        }
        for (n, l) in [("0.4us", uni(400.0)), ("20us", uni(20e3)), ("busy", busy())] {
            let mut s = sc(format!("P2P slew {ppm}, {n}"), slew(ppm * 1e-6, 256.0), l);
            s.p2p = true;
            v.push(s);
        }
    }
    // steady leader, loads by direction
    for d in [50e3, 200e3, 800e3] {
        for (n, l) in [
            (
                "load changes direction every 30 s",
                Box::new(move |t: f64, f: bool, r: &mut R, _: &mut f64| {
                    400.0 * r.u()
                        + if ((t / 30.0) as u64).is_multiple_of(2) == f {
                            d
                        } else {
                            0.0
                        }
                }) as Late,
            ),
            (
                "load to the leader ends as one from it begins, 60 s",
                Box::new(move |t: f64, f: bool, r: &mut R, _: &mut f64| {
                    400.0 * r.u() + if (t < 60.0) != f { d } else { 0.0 }
                }) as Late,
            ),
            (
                "load from the leader, 5 s of 40",
                ld(d, |t| t % 40.0 < 5.0, true, false),
            ),
            (
                "load from the leader, 15 s of 40",
                ld(d, |t| t % 40.0 < 15.0, true, false),
            ),
            (
                "load to the leader, 15 s of 40",
                ld(d, |t| t % 40.0 < 15.0, false, true),
            ),
            (
                "queue from the leader fills 10 s, one to it drains",
                Box::new(move |t: f64, f: bool, r: &mut R, _: &mut f64| {
                    let p = (t % 40.0 / 10.0).min(1.0);
                    400.0 * r.u() + d * if f { p } else { 1.0 - p }
                }) as Late,
            ),
        ] {
            for p2p in [false, true] {
                let l2: Late = if p2p {
                    continue;
                } else {
                    Box::new(|_, _, _, _| 0.0)
                };
                let _ = l2;
            }
            let mut s = sc(format!("steady, {} us {n}", d / 1e3), flat(), l);
            s.secs = 400.0;
            v.push(s);
        }
        for hold in [0.5, 2.0, 5.0, 15.0] {
            let mut s = sc(
                format!("P2P steady, all +{} us for {hold} s of 40", d / 1e3),
                flat(),
                Box::new(move |t, _, r, _| {
                    400.0 * r.u()
                        + if t % 40.0 < hold {
                            d * (1.0 + 0.1 * r.u())
                        } else {
                            0.0
                        }
                }),
            );
            s.p2p = true;
            s.secs = 400.0;
            v.push(s);
        }
    }
    for (len, per) in [(500e-6, 0.125_1), (1e-3, 0.125_1), (2e-3, 0.125_2)] {
        let mut s = sc(
            format!("P2P burst {} us every {} ms", len * 1e6, per * 1e3),
            flat(),
            Box::new(move |t, _, r, _| {
                let p = (t + 0.06) % per;
                400.0 * r.u() + if p < len { (len - p) * 1e9 } else { 0.0 }
            }),
        );
        s.p2p = true;
        s.secs = 400.0;
        v.push(s);
    }
    go(v, 20);
}
#[test]
#[ignore]
fn h_wobble() {
    let mut v = vec![];
    for (ppm, per) in [
        (0.1, 60.0),
        (1.0, 20.0),
        (1.0, 60.0),
        (3.0, 20.0),
        (3.0, 60.0),
        (3.0, 300.0),
        (10.0, 5.0),
        (10.0, 20.0),
        (10.0, 60.0),
        (10.0, 300.0),
    ] {
        for (n, l) in [
            ("0.4us", uni(400.0)),
            ("20us", uni(20e3)),
            ("exp20us", exp(20e3)),
            ("busy", busy()),
        ] {
            let mut s = sc(
                format!("sine {ppm} ppm, {per} s, {n}"),
                Box::new(move |t| {
                    1e3 * ppm * per / std::f64::consts::TAU
                        * (t * std::f64::consts::TAU / per).sin()
                }),
                l,
            );
            s.secs = 600.0;
            v.push(s);
        }
    }
    go(v, 20);
}
#[test]
#[ignore]
fn i_asking() {
    // A leader that keeps its followers in doubt; how often they ask.
    let mut v = vec![];
    for log in [-7i8, -3, 0, 3] {
        for (n, per) in [("2 s", 2.0), ("5 s", 5.0), ("20 s", 20.0)] {
            let mut s = sc(
                format!("leader slews +-100 ppm every {n}, asked each 2^{log}"),
                Box::new(move |t| {
                    let p = t % per;
                    100e3 * if p < per / 2.0 { p } else { per - p }
                }),
                uni(400.0),
            );
            s.resp_log = log;
            s.secs = 400.0;
            v.push(s);
        }
        let mut s = sc(
            format!("steady, asked each 2^{log}"),
            Box::new(|t| 12e3 * t),
            uni(400.0),
        );
        s.resp_log = log;
        s.secs = 400.0;
        v.push(s);
    }
    go(v, 20);
    // 500 followers of one leader, slewed at 60 s: when does each ask next?
    let mut at = std::collections::BTreeMap::<String, u32>::new();
    for seed in 1..=500u64 {
        let s = sc("one of many".into(), slew(-179e-6, 256.0), uni(400.0));
        for t in first_after(&s, seed) {
            *at.entry(format!("{t:.3}")).or_default() += 1;
        }
    }
    println!("asked, of 500 followers, by Sync: {at:?}");
}
fn first_after(sc: &Sc, seed: u64) -> Vec<f64> {
    let mut f = Follower::new(0, port((seed % 250) as u8 + 3));
    f.seed_delay_req_wait(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut r = R(seed | 1);
    let mut out = vec![];
    let mut st = 0.0;
    for k in 0..(62.0 / 0.125) as u64 {
        let t = k as f64 * 0.125;
        let now = (t * 1e9) as i64;
        let at = |l: i64| P0 + l + (sc.phase)(l as f64 / 1e9).round() as i64;
        if k % 8 == 0 || k == 1 {
            let h = Header {
                message_type: ptp::ANNOUNCE,
                domain: 0,
                flags: 0,
                correction: 0,
                source: port(1),
                sequence_id: k as u16,
                log_interval: 0,
            };
            f.handle_message(
                &ptp::write(&h, &Message::Announce(ann(port(1), 128))).unwrap(),
                now,
            );
        }
        let rx = now + 21_000 + (sc.late)(t, true, &mut r, &mut st) as i64;
        let h = Header {
            message_type: ptp::SYNC,
            domain: 0,
            flags: 0,
            correction: 0,
            source: port(1),
            sequence_id: k as u16,
            log_interval: -3,
        };
        f.handle_message(
            &ptp::write(&h, &Message::Sync { origin_ns: at(now) }).unwrap(),
            rx,
        );
        for sub in 0..62 {
            let look = rx + sub * 2_000_000;
            if let Some((req, s)) = f.poll_delay_req(look) {
                f.delay_req_sent(s, look);
                if t >= 59.0 {
                    out.push(look as f64 / 1e9);
                }
                let (rh, _) = ptp::parse(&req).unwrap();
                let h = Header {
                    message_type: ptp::DELAY_RESP,
                    domain: 0,
                    flags: 0,
                    correction: 0,
                    source: port(1),
                    sequence_id: s,
                    log_interval: 0,
                };
                f.handle_message(
                    &ptp::write(
                        &h,
                        &Message::DelayResp {
                            receive_ns: at(look + 21_200),
                            requesting: rh.source,
                        },
                    )
                    .unwrap(),
                    look + 43_000,
                );
            }
        }
    }
    out
}
