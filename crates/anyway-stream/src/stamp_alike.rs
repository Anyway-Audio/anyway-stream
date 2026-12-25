// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Late stamps that are alike: the stamp line against the same without its
//! quick path and against the old one, for blocks taken late in bursts, held
//! off, woken on ticks and taken away by a host. Each test prints what it
//! finds and asserts nothing. A run simulates `ALIKE_SECS` seconds of each
//! case (default 60, about a second in all); `ALIKE_SECS=600` is the long one:
//! `ALIKE_SECS=600 cargo test -p anyway-stream --lib stamp_alike -- --nocapture`.
use crate::{
    stamp_line::StampLine as New, stamp_noquick::StampLine as Slow, stamp_old::StampLine as Old,
};
struct Rng(u64);
impl Rng {
    fn f(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}
#[derive(Default)]
struct R {
    jumps: [u64; 4],
    err: [f64; 4],
    over: [f64; 4],
    steps: [u64; 3],
    hours: f64,
}

/// `late(i, end_ms, rng)`: how late the thread takes block `i`, whose last frame is there at `end_ms`.
fn run(ms: f64, ppm: f64, seed: u64, res: &mut R, late: &mut dyn FnMut(u64, f64, &mut Rng) -> f64) {
    let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    (0..5).for_each(|_| {
        r.f();
    });
    let frames = (ms * 48.0).round() as u32;
    let dur = f64::from(frames) / 48.0 / (1.0 + ppm * 1e-6);
    let (mut a, mut b, mut c) = (New::new(48_000), Slow::new(48_000), Old::new(48_000));
    let mut t = 5e3 + r.f() * 100.0;
    let mut last = [0.0f64; 4];
    let secs = std::env::var("ALIKE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60.0);
    let n = (secs * 1e3 / dur) as u64;
    for i in 0..n {
        let l = late(i, t + dur, &mut r);
        let s = ((t + l) * 1e6).round() as i64;
        let truth = t * 1e6;
        let e = [
            l,
            (a.block(s, frames) as f64 - truth) / 1e6,
            (b.block(s, frames) as f64 - truth) / 1e6,
            (c.block(s, frames) as f64 - truth) / 1e6,
        ];
        if i > 5 {
            for k in 0..4 {
                res.jumps[k] += u64::from((e[k] - last[k]).abs() > 1.0);
                res.err[k] += e[k].abs() * dur;
                res.over[k] += dur;
            }
        }
        last = e;
        t += dur;
    }
    res.steps[0] += a.counts.steps;
    res.steps[1] += b.counts.steps;
    res.steps[2] += c.counts.steps;
    res.hours += secs / 3600.0;
}
fn show(what: &str, r: &R) {
    let h = |x: u64| x as f64 / r.hours;
    let m = |k: usize| r.err[k] / r.over[k];
    println!("{what}: jumps/h raw {:.0} NEW {:.1} without-quick {:.1} old {:.1} | false steps/h NEW {:.1} without-quick {:.1} old {:.1} | mean error ms raw {:.2} NEW {:.3} without-quick {:.3} old {:.3}",
        h(r.jumps[0]), h(r.jumps[1]), h(r.jumps[2]), h(r.jumps[3]), h(r.steps[0]), h(r.steps[1]), h(r.steps[2]), m(0), m(1), m(2), m(3));
}
const BLOCKS: [f64; 5] = [2.6667, 5.0, 10.0, 21.3333, 10.6667];

/// Now and then `n` blocks in a row late by one amount, alike to `noise`.
#[test]
fn alike_1_bursts() {
    for noise in [0.0, 0.05, 0.1, 0.3] {
        for n in 1..=5u64 {
            for ms in [10.0, 21.3333] {
                let mut res = R::default();
                for seed in 1..=6 {
                    let gap = (700.0 / ms) as u64 + seed * 7;
                    run(ms, 40.0, seed, &mut res, &mut |i, _, r| {
                        (if i % gap < n && i > gap { 10.0 } else { 0.0 }) + r.f() * noise
                    });
                }
                show(
                    &format!(
                        "{n} in a row 10 ms late, alike to {noise}, blocks {ms}, each 0.7-1 s"
                    ),
                    &res,
                );
            }
        }
    }
}
/// The thread cannot run for `hold` ms in each `period`: a block that ends in it is taken at its end.
#[test]
fn alike_2_periodic_hold_off() {
    for hold in [9.0, 10.0, 15.0, 20.0, 30.0] {
        for period in [20.0f64, 30.0, 40.0, 100.0, 250.0, 1000.0, 1003.0] {
            if hold >= period {
                continue;
            }
            let mut res = R::default();
            for (k, ms) in BLOCKS.iter().enumerate() {
                for ppm in [-60.0, 5.0, 80.0] {
                    run(*ms, ppm, k as u64 + 3, &mut res, &mut |_, end, r| {
                        let p = end.rem_euclid(period);
                        (if p < hold { hold - p } else { 0.0 }) + r.f() * 0.03
                    });
                }
            }
            show(&format!("held {hold} of each {period} ms"), &res);
        }
    }
}
/// Woken only on a tick of `tick` ms (a slow timer, power saving, a guest's scheduler), some of the time or always.
#[test]
fn alike_3_ticks() {
    for tick in [10.0f64, 15.625, 20.0, 30.0] {
        for share in ["always", "for 40 ms each 0.8 s", "for 3 s each 10 s"] {
            let mut res = R::default();
            for (k, ms) in BLOCKS.iter().enumerate() {
                for ppm in [-60.0, 5.0, 80.0] {
                    run(*ms, ppm, k as u64 + 9, &mut res, &mut |_, end, r| {
                        let on = match share {
                            "always" => true,
                            "for 3 s each 10 s" => end.rem_euclid(10_000.0) < 3_000.0,
                            _ => end.rem_euclid(800.0) < 40.0,
                        };
                        (if on {
                            (tick - end.rem_euclid(tick)) % tick
                        } else {
                            0.0
                        }) + r.f() * 0.03
                    });
                }
            }
            show(&format!("woken on ticks of {tick} ms, {share}"), &res);
        }
    }
}
/// A guest whose host takes the processor away: at random, for one or two slices of `slice` ms.
#[test]
fn alike_4_stolen() {
    for slice in [10.0f64, 12.0, 30.0] {
        for each_s in [0.3, 2.0, 20.0] {
            let mut res = R::default();
            for (k, ms) in BLOCKS.iter().enumerate() {
                for ppm in [-60.0, 5.0, 80.0] {
                    let (mut from, mut to) = (6e3, 6e3);
                    run(*ms, ppm, k as u64 + 20, &mut res, &mut |_, end, r| {
                        while end >= to {
                            from = to - (each_s * 1e3) * (1.0 - r.f()).ln();
                            to = from + slice * (1.0 + (r.f() * 2.0).floor());
                        }
                        (if end >= from { to - end } else { 0.0 }) + r.f() * 0.03
                    });
                }
            }
            show(
                &format!("stolen {slice} or twice that, each {each_s} s or so"),
                &res,
            );
        }
    }
}
