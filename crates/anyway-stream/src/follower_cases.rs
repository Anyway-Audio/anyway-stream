// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The follower against 215 cases of what a leader and a network do: from
//! the review of 2026-12-22, which found with them that a short load on a
//! quiet link was taken for a leader being slewed, and that the error stated
//! froze when Syncs were refused.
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
}
fn run(sc: &Sc, seed: u64, trace: bool) -> Out {
    let mut o = Out::default();
    let mut r = R(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut f = Follower::new(0, port(9));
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
                            origin_ns: t_at(ph, now),
                        },
                    )
                    .unwrap(),
                    rx,
                );
            }
        }
        let at = now.max(last_rx);
        if let Some((req, s)) = f.poll_delay_req(at) {
            f.delay_req_sent(s, at);
            let to = f.status().master;
            let (rh, _) = ptp::parse(&req).unwrap();
            if t < sc.syncs_until {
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
                        log_interval: 0,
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
        let look = now + ns(sc.dt * 0.8);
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
        o.locked += 1;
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
        for _ in 0..12 {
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
        println!("{:54} lock {:5.1}% lost {:3} | err us rms {:7.2} p99 {:7.2} worst {:7.1} @{:.0} >10us {:5.2}s/run | bound med {:6.2} p99 {:7.2} holds {:6.2}% needs x{:.2}(99.9%) x{:.2}(all) x{:.2}(all, full window) | rms/std {:.2} | false {:.2}s, {:.0}us said {:.1}",
                sc.name, 100.0 * l / t.n as f64, t.unl, (t.err2 / l).sqrt() / 1e3, t.errs[((t.errs.len() - 1) as f64 * 0.99) as usize] / 1e3, t.worst / 1e3, t.worst_at, t.over10 / seeds as f64, t.bound[t.bound.len() / 2] / 1e3, t.bound[(t.bound.len() - 1) * 99 / 100] / 1e3, 100.0 - 100.0 * t.beyond as f64 / l, q(0.999), q(1.0), full.last().copied().unwrap_or(0.0), (t.err2 / t.std2.max(1e-9)).sqrt(), t.lie_s, t.lie_worst / 1e3, t.lie_bound / 1e3);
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
        assert!(worst < 5.0 && covered == 1.0 && lost == 0, "{hold} s");
    }
    for (len, per) in [(500e-6, 0.125_1), (1e-3, 0.125_1), (2e-3, 0.125_2)] {
        let burst = move |t: f64, forward, r: &mut R, _: &mut f64| {
            let p = (t + 0.06) % per;
            let waits = if forward && p < len { len - p } else { 0.0 };
            400.0 * r.u() + waits * 1e9
        };
        let (worst, covered, lost) = sum_up(&steady("burst", Box::new(burst)));
        assert!(worst < 5.0 && covered == 1.0 && lost == 0, "{len} {per}");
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
