// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The stamp line against the truth, and against the stamps as they came: cards of every rate,
//! block and drift, under load of every kind, that lose frames, give too many, or have their
//! clock set. Short unless `ANYWAY_STAMP_CASES` says more than 20 cases of each kind
//! (`ANYWAY_STAMP_SEED`: others); `--nocapture` shows the figures.

use crate::capture::{self, CaptureSource};
use crate::clock::{ClockModel, MediaClock};
use crate::send_session::PacketSource;
use crate::stamp_line::StampLine;

struct Rng(u64);
impl Rng {
    fn new(s: u64) -> Rng {
        let mut r = Rng(s.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        for _ in 0..5 {
            r.f();
        }
        r
    }
    fn f(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn n(&mut self, n: usize) -> usize {
        (self.f() * n as f64) as usize % n
    }
    fn p(&mut self, p: f64) -> bool {
        self.f() < p
    }
    fn of(&mut self, l: &[f64]) -> f64 {
        l[self.n(l.len())]
    }
}
const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
fn env(n: &str, d: u64) -> u64 {
    std::env::var(n)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(d)
}

/// More than the short run is asked for.
fn long() -> bool {
    env("ANYWAY_STAMP_CASES", 20) > 20
}

/// How late stamps are, in ms.
#[derive(Clone, Copy, Debug)]
struct Late {
    jitter: f64,
    p: f64,
    most: f64,
    runs: bool,
    every: usize,
    by: f64,
}
impl Late {
    const NONE: Late = Late {
        jitter: 0.0,
        p: 0.0,
        most: 0.0,
        runs: false,
        every: 0,
        by: 0.0,
    };
}
struct LateState {
    left: f64,
    block: usize,
}
impl LateState {
    fn next(&mut self, l: &Late, r: &mut Rng, dur_ms: f64) -> f64 {
        self.block += 1;
        let mut late = r.f() * l.jitter;
        if l.every > 0 && self.block.is_multiple_of(l.every) {
            late += l.by;
        }
        if l.runs {
            // Load that lasts: a time in which each one is late.
            if self.left > 0.0 {
                self.left -= dur_ms;
                late += r.f() * l.most;
            } else if r.p(l.p * 0.05) {
                self.left = 20.0 + r.f() * 400.0;
            }
        } else if r.p(l.p) {
            late += r.f() * l.most;
        }
        late
    }
}

#[derive(Default, Clone, Debug)]
struct Sum {
    cases: u64,
    secs: f64,
    real: u64,
    steps: u64,
    raw_jumps: u64,
    new_jumps: u64,
    raw: f64,
    new: f64,
    worse5: u64,
    windows5: u64,
    worst5: (f64, f64, u64),
    longest_off_ms: f64,
    longest_seed: u64,
    recover_ms: f64,
    recover_seed: u64,
    stuck: u64,
}

/// One card for `secs`, load off for the last 3 s. Errors in ms.
fn case(seed: u64, class: usize, sum: &mut Sum) {
    let mut r = Rng::new(
        seed.wrapping_mul(31)
            .wrapping_add(class as u64 * 1_000_000_007),
    );
    let rate = RATES[r.n(6)];
    let kind = r.n(4);
    let fixed = [
        16.0, 32.0, 64.0, 128.0, 256.0, 480.0, 512.0, 1024.0, 2048.0, 4096.0,
    ];
    let one = r.of(&fixed);
    let base_ppm = (r.f() * 2.0 - 1.0) * 950.0;
    let warm = r.f() * 50.0;
    let period = 20.0 + r.f() * 100.0;
    let j = r.of(&[0.0, 0.05, 0.3, 0.9]);
    let late = match class {
        0 => Late {
            jitter: j,
            ..Late::NONE
        },
        1 => Late {
            jitter: j,
            p: r.of(&[0.001, 0.01, 0.05]),
            most: r.of(&[3.0, 20.0, 60.0]),
            ..Late::NONE
        },
        2 => Late {
            jitter: j,
            p: r.of(&[0.1, 0.3, 0.6]),
            most: r.of(&[3.0, 20.0, 60.0]),
            ..Late::NONE
        },
        3 => Late {
            jitter: j,
            p: 0.05,
            most: r.of(&[3.0, 20.0, 60.0]),
            runs: true,
            ..Late::NONE
        },
        4 => Late {
            jitter: r.of(&[0.0, 0.05, 0.3]),
            every: 2 + r.n(4),
            by: r.of(&[1.5, 3.0, 5.0, 10.0]),
            ..Late::NONE
        },
        _ => Late {
            jitter: j,
            ..Late::NONE
        },
    };
    let events = [0.0, 0.0, 0.1][r.n(3)] + if class == 5 { 0.2 } else { 0.0 };
    let secs = 40.0;
    let mut line = StampLine::new(rate);
    let mut ls = LateState {
        left: 0.0,
        block: 0,
    };
    let (mut t, mut prev_raw, mut prev_new) = (5e9f64, 0.0f64, 0.0f64);
    let from = t;
    let mut clock = 0.0f64; // what local time is ahead by
    let (mut w, mut off_since): (Vec<(f64, f64)>, Option<f64>) = (vec![], None);
    let (mut win_raw, mut win_new, mut win_t) = (0.0, 0.0, 0.0);
    let mut last_load = t;
    let mut settled = None;
    while t - from < secs * 1e9 {
        let at = (t - from) / 1e9;
        let quiet = at > secs - 3.0;
        let frames = match kind {
            0 | 1 => one as u32,
            2 => 1 + r.n(2048) as u32,
            _ => fixed[r.n(10)] as u32,
        };
        let ppm = base_ppm + warm * (std::f64::consts::TAU * at / period).sin();
        let dur = f64::from(frames) * 1e9 / (f64::from(rate) * (1.0 + ppm * 1e-6));
        if !quiet && at > 1.0 && r.p(events * dur / 1e9) {
            sum.real += 1;
            match r.n(if class == 5 { 4 } else { 2 }) {
                0 => t += r.of(&[1.2, 2.0, 5.0, 22.0, 100.0]) * 1e6, // lost
                1 => clock -= r.of(&[1.2, 2.0, 5.0, 22.0]) * 1e6,    // gained, or set back
                2 => {
                    clock += 3_600e9;
                } // slept
                _ => clock += (r.f() - 0.5) * 2e9,                   // set
            }
        }
        let l = ls.next(if quiet { &Late::NONE } else { &late }, &mut r, dur / 1e6);
        if quiet && settled.is_none() {
            last_load = t;
            settled = Some(f64::NAN);
        }
        let truth = t + clock;
        let raw = l;
        let new = (line.block((truth + l * 1e6).round() as i64, frames) as f64 - truth) / 1e6;
        if (raw - prev_raw).abs() > 1.0 {
            sum.raw_jumps += 1;
        }
        if (new - prev_new).abs() > 1.0 {
            sum.new_jumps += 1;
        }
        (prev_raw, prev_new) = (raw, new);
        let d = dur / 1e9;
        sum.raw += raw.abs().min(200.0) * d;
        sum.new += new.abs().min(200.0) * d;
        sum.secs += d;
        win_raw += raw.abs().min(200.0) * d;
        win_new += new.abs().min(200.0) * d;
        win_t += d;
        if win_t >= 5.0 {
            w.push((win_raw / win_t, win_new / win_t));
            (win_raw, win_new, win_t) = (0.0, 0.0, 0.0);
        }
        if new.abs() > 1.0 {
            let s = *off_since.get_or_insert(t);
            let ms = (t + dur - s) / 1e6;
            if ms > sum.longest_off_ms {
                sum.longest_off_ms = ms;
                sum.longest_seed = seed;
            }
        } else {
            off_since = None;
        }
        if quiet && new.abs() > 0.3 {
            settled = Some((t + dur - last_load) / 1e6);
        }
        t += dur;
    }
    if let Some(ms) = settled.filter(|m| !m.is_nan()) {
        if ms > sum.recover_ms {
            sum.recover_ms = ms;
            sum.recover_seed = seed;
        }
        if ms > 2_900.0 {
            sum.stuck += 1;
        }
    }
    for (a, b) in w {
        sum.windows5 += 1;
        if b > a + 0.3 {
            sum.worse5 += 1;
            if b - a > sum.worst5.1 - sum.worst5.0 {
                sum.worst5 = (a, b, seed);
            }
        }
    }
    sum.steps += line.counts.steps;
    sum.cases += 1;
}

#[test]
fn line_against_the_truth() {
    let n = env("ANYWAY_STAMP_CASES", 20);
    for (class, name) in [
        "jitter only",
        "a late one now and then",
        "many late",
        "runs of late",
        "every k-th late by one amount",
        "events: lost, gained, slept, set",
    ]
    .iter()
    .enumerate()
    {
        let mut s = Sum::default();
        (0..n).for_each(|c| case(env("ANYWAY_STAMP_SEED", 1) * 1_000_000 + c, class, &mut s));
        println!("{name}: {} cases {:.0} s | mean error ms raw {:.3} new {:.3} | jumps raw {} new {} | steps {} real {} | 5 s windows worse than raw by 0.3 ms: {}/{} worst raw {:.2} new {:.2} seed {} | longest over 1 ms off {:.0} ms seed {} | after load ends right within {:.0} ms seed {}, stuck {}",
            s.cases, s.secs, s.raw / s.secs, s.new / s.secs, s.raw_jumps, s.new_jumps, s.steps, s.real, s.worse5, s.windows5, s.worst5.0, s.worst5.1, s.worst5.2, s.longest_off_ms, s.longest_seed, s.recover_ms, s.recover_seed, s.stuck);
        assert_eq!(s.stuck, 0, "{name}");
        // Two steps close to each other may add up.
        assert!(
            s.longest_off_ms < 1_500.0,
            "{name}: seed {}",
            s.longest_seed
        );
        assert!(s.recover_ms < 400.0, "{name}: seed {}", s.recover_seed);
        // The last kind has steps only: they are believed later than a stamp is.
        if class < 5 {
            assert!(s.new / s.secs < (s.raw / s.secs).max(0.25), "{name}");
        }
    }
}

/// The clock goes back, or the card gave more, by x while some stamps are late: how long until believed.
#[test]
fn a_step_back_under_load() {
    for (what, late) in [
        ("none late", Late::NONE),
        (
            "5 % late to 20 ms",
            Late {
                p: 0.05,
                most: 20.0,
                ..Late::NONE
            },
        ),
        (
            "10 % late to 20 ms",
            Late {
                p: 0.1,
                most: 20.0,
                ..Late::NONE
            },
        ),
        (
            "30 % late to 20 ms",
            Late {
                p: 0.3,
                most: 20.0,
                ..Late::NONE
            },
        ),
        (
            "every 3rd by 5 ms",
            Late {
                every: 3,
                by: 5.0,
                ..Late::NONE
            },
        ),
        (
            "every 2nd by 10 ms",
            Late {
                every: 2,
                by: 10.0,
                ..Late::NONE
            },
        ),
    ] {
        for frames in [64u32, 480, 1024] {
            for by in [-2.0f64, -5.0, -10.0, 5.0, 10.0] {
                let mut all: Vec<f64> = vec![];
                let mut steps = 0;
                for seed in 0..200 {
                    let mut r = Rng::new(seed + 77);
                    let mut line = StampLine::new(48_000);
                    let mut ls = LateState {
                        left: 0.0,
                        block: 0,
                    };
                    let dur = f64::from(frames) / 48.0;
                    let (mut t, mut off) = (1e4f64, 0.0);
                    for _ in 0..100 {
                        line.block((t * 1e6) as i64, frames);
                        t += dur;
                    }
                    off += by;
                    let begun = t;
                    let mut right = f64::MAX;
                    let mut good = 0;
                    while t - begun < 30_000.0 {
                        let l = ls.next(&late, &mut r, dur);
                        let e = line.block(((t + off + l) * 1e6) as i64, frames) as f64 / 1e6
                            - (t + off);
                        if e.abs() < 0.9 {
                            good += 1;
                            if good == 1 {
                                right = t - begun;
                            }
                        } else {
                            good = 0;
                            right = f64::MAX;
                        }
                        t += dur;
                        if good > 20 {
                            break;
                        }
                    }
                    steps += line.counts.steps;
                    all.push(right.min(30_000.0));
                }
                all.sort_by(f64::total_cmp);
                assert!(
                    all[199] <= 400.0,
                    "{what}, blocks of {frames}, step {by} ms: {}",
                    all[199]
                );
                println!("{what}, blocks of {frames}, step {by} ms: right after ms median {:.0} 95 % {:.0} worst {:.0}; steps {:.2}", all[100], all[190], all[199], steps as f64 / 200.0);
            }
        }
    }
}

/// Two inputs of one sound: how far apart, raw and new.
#[test]
fn two_inputs_in_step() {
    let length = if long() { 600_000 } else { 60_000 };
    for (what, late) in [
        (
            "quiet, 0.05 ms",
            Late {
                jitter: 0.05,
                ..Late::NONE
            },
        ),
        (
            "0.9 ms jitter",
            Late {
                jitter: 0.9,
                ..Late::NONE
            },
        ),
        (
            "5 % late to 20 ms",
            Late {
                jitter: 0.3,
                p: 0.05,
                most: 20.0,
                ..Late::NONE
            },
        ),
        (
            "30 % late to 20 ms",
            Late {
                jitter: 0.3,
                p: 0.3,
                most: 20.0,
                ..Late::NONE
            },
        ),
    ] {
        for (fa, fb) in [(480u32, 480u32), (64, 1024)] {
            let mut r = Rng::new(5);
            let mut run = |frames: u32, ppm: f64| {
                let mut line = StampLine::new(48_000);
                let mut ls = LateState {
                    left: 0.0,
                    block: 0,
                };
                let dur = f64::from(frames) / 48.0 / (1.0 + ppm * 1e-6);
                let (mut raw, mut new) = (vec![0.0f64; length], vec![0.0f64; length]);
                let (mut t, mut filled) = (1e4f64, 0usize);
                while filled < length {
                    let l = ls.next(&late, &mut r, dur);
                    let e = line.block(((t + l) * 1e6) as i64, frames) as f64 / 1e6 - t;
                    t += dur;
                    while filled < length && (filled as f64) < t - 1e4 {
                        raw[filled] = l;
                        new[filled] = e;
                        filled += 1;
                    }
                }
                (raw, new)
            };
            let (a, b) = (run(fa, 60.0), run(fb, -40.0));
            let stat = |x: &[f64], y: &[f64]| {
                let mut d: Vec<f64> = x
                    .iter()
                    .zip(y)
                    .skip(1000)
                    .map(|(a, b)| (a - b).abs())
                    .collect();
                let mean: f64 =
                    x.iter().zip(y).skip(1000).map(|(a, b)| a - b).sum::<f64>() / d.len() as f64;
                d.sort_by(f64::total_cmp);
                (mean, d[d.len() * 99 / 100], d[d.len() - 1])
            };
            assert!(stat(&a.1, &b.1).0.abs() < 0.15, "{what}, blocks {fa}/{fb}");
            println!(
                "{what} blocks {fa}/{fb}: apart ms (mean, 99 %, worst) raw {:.3?} new {:.3?}",
                stat(&a.0, &b.0),
                stat(&a.1, &b.1)
            );
        }
    }
}

/// A send of a level: (ms of silence, tightest margin) after the card loses `lost_ms`, and a tone's breaks.
fn send(
    raw: bool,
    frames: usize,
    delay: f64,
    lost_ms: f64,
    late: impl Fn(usize) -> f64,
    tone: bool,
) -> (f64, f64, usize) {
    let (mut w, reader) = capture::buffer(1, 48_000, 96_000);
    let mut s = CaptureSource::new(reader, 1, 48_000, &[0], delay).unwrap();
    let (model, media) = (
        ClockModel::fixed(0, 0),
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
    );
    let (mut frame, mut packet, mut silent, mut margin, mut broken) =
        (0usize, 0i64, 0usize, f64::MAX, 0);
    let mut last = 0f32;
    let mut out = [0f32; 48];
    for block in 0..(3 * 48_000 / frames) {
        if block == 48_000 / frames {
            frame += (lost_ms * 48.0) as usize;
        }
        // Taken once its last frame is there, and the thread runs.
        let l = late(block);
        let there = (frame + frames) as f64 / 48.0 + 0.2 + l;
        while (packet as f64) < there {
            s.fill(packet * 48, &model, &media, &mut out);
            let m = s.take_margin_ms();
            if packet > 500 {
                margin = margin.min(m.unwrap());
                for x in out {
                    silent += usize::from(!tone && x.abs() < 0.01);
                    broken += usize::from(tone && (x - last).abs() > 0.035);
                    last = x;
                }
            } else {
                last = out[47];
            }
            packet += 1;
        }
        let audio: Vec<f32> = (frame..frame + frames)
            .map(|f| {
                if tone {
                    (0.5 * (std::f64::consts::TAU * 437.0 * f as f64 / 48_000.0).sin()) as f32
                } else {
                    0.5
                }
            })
            .collect();
        let at = ((frame as f64 / 48.0 + l) * 1e6) as i64;
        if raw {
            w.write_raw(&audio, at)
        } else {
            w.write(&audio, at)
        }
        frame += frames;
    }
    (silent as f64 / 48.0, margin, broken)
}

#[test]
fn what_a_card_that_loses_audio_sounds_like() {
    let delays: &[f64] = if long() { &[25.0, 40.0, 60.0] } else { &[25.0] };
    let losses: &[f64] = if long() {
        &[2.0, 5.0, 10.0, 22.0, 43.0]
    } else {
        &[5.0, 22.0]
    };
    let blocks: &[usize] = if long() {
        &[64, 480, 512, 960]
    } else {
        &[480, 960]
    };
    for &frames in blocks {
        for &delay in delays {
            for &lost in losses {
                let a = send(true, frames, delay, lost, |_| 0.0, false);
                let b = send(false, frames, delay, lost, |_| 0.0, false);
                // Large ones are believed at the second block (or after 8 ms), others at the fourth.
                let blocks = if lost > 8.0 { 1.1 } else { 3.1 };
                let most = a.0 + (blocks * frames as f64 / 48.0).max(11.0);
                assert!(
                    b.0 <= most,
                    "blocks of {frames}, {delay} ms, {lost} lost: {} after {}",
                    b.0,
                    a.0
                );
                println!("block {frames} delay {delay} lost {lost} ms: silence ms raw {:.1} new {:.1}; margin raw {:.1} new {:.1}; tone breaks {} {}", a.0, b.0, a.1, b.1,
                    send(true, frames, delay, lost, |_| 0.0, true).2, send(false, frames, delay, lost, |_| 0.0, true).2);
            }
        }
    }
    for late in [1.5, 3.0, 8.0, 12.0] {
        let f = |b: usize| if b == 100 { late } else { 0.0 };
        assert_eq!(send(false, 480, 25.0, 0.0, f, true).2, 0, "{late} ms late");
        println!("one block {late} ms late at 25 ms: tone breaks raw {} new {}, silence raw {:.1} new {:.1}", send(true, 480, 25.0, 0.0, f, true).2, send(false, 480, 25.0, 0.0, f, true).2,
            send(true, 480, 25.0, 0.0, f, false).0, send(false, 480, 25.0, 0.0, f, false).0);
    }
}

/// Drift beyond the 1000 ppm said, and an exact thousand with jitter.
#[test]
fn drift() {
    for ppm in [-6000.0, -3000.0, -2000.0, -1000.0, 1000.0, 3000.0f64] {
        for jitter in [0.0, 0.3, 0.9] {
            let mut r = Rng::new(3);
            let mut line = StampLine::new(48_000);
            let (mut t, mut worst, mut sum, mut n) = (1e10f64, 0.0f64, 0.0, 0);
            for b in 0..60_000 {
                let e = line.block((t + r.f() * jitter * 1e6) as i64, 480) as f64 - t;
                if b > 100 {
                    worst = worst.max(e.abs());
                    sum += e;
                    n += 1;
                }
                t += 1e7 / (1.0 + ppm * 1e-6);
            }
            if ppm.abs() <= 1_000.0 {
                assert!(
                    worst < 1e6 && line.counts.steps <= 1,
                    "{ppm} ppm, jitter {jitter}: {worst}"
                );
            }
            println!(
                "{ppm} ppm jitter {jitter}: worst {:.3} mean {:.3} ms (raw mean {:.3}) {:?}",
                worst / 1e6,
                sum / n as f64 / 1e6,
                jitter / 2.0,
                line.counts
            );
        }
    }
}
