// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Golden vectors for `CardClock::advance`, in `tests/golden/clock_advance.txt`.
//!
//! Each line is one call and its result, all integers (floats as their
//! IEEE 754 bit patterns in hex), so that a port of the clock (the Windows
//! driver's C fallback, design note §8 item 7) can replay the file and
//! compare bit for bit:
//!
//! ```text
//! new <now> <ticks_per_second>
//! adv <now> <target_host> <target_frame_bits> <target_ratio_bits> -> <host> <frame> <ticks_per_frame_bits>
//! adv <now> none -> <host> <frame> <ticks_per_frame_bits>
//! ```
//!
//! Run with and without the default `std` feature: without it the clock's
//! floor and sqrt come from `libm`, and the file must still match.
//! `PARADISO_BLESS_GOLDEN=1` rewrites the file.

use paradiso_card_layout::{CardClock, ClockTarget};

/// xorshift64*.
fn rng(mut s: u64) -> impl FnMut() -> u64 {
    move || {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        s.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn generate() -> String {
    let mut out = String::new();
    // (ticks per second, seed, kind of target)
    let scenarios: [(u64, u64, u32); 8] = [
        (10_000_000, 1, 0), // no target
        (10_000_000, 2, 1), // fixed line, +100 ppm, phase error
        (10_000_000, 3, 2), // re-anchored each call, -1000 ppm
        (24_000_000, 4, 3), // fixed line, ratio past the clamp
        (24_000_000, 5, 4), // target appears and goes
        (10_000_000, 6, 5), // wild values
        (3_579_545, 7, 1),  // an odd tick rate
        (10_000_000, 8, 6), // long gaps (beyond MAX_STEPS)
    ];
    for (tps, seed, kind) in scenarios {
        let mut next = rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let start = 1_000_000_007u64.wrapping_mul(seed);
        let mut clock = CardClock::new(start, tps as f64);
        out.push_str(&format!("new {start} {tps}\n"));
        let mut now = start;
        for i in 0..300u64 {
            let step = match kind {
                6 => tps * (1 + next() % 40),
                _ => tps / 1000 + next() % (tps / 2),
            };
            now = now.wrapping_add(step);
            let wild = [
                (0u64, f64::INFINITY, 1.0f64),
                (u64::MAX, 0.0, 1.0),
                (now, f64::NAN, 1.0),
                (now, 0.0, 0.0),
                (now, 0.0, -1.0),
                (now, 1e300, f64::NEG_INFINITY),
            ];
            let target = match kind {
                0 => None,
                1 => Some(ClockTarget {
                    host_ticks: start,
                    frame: 480.0,
                    ratio: 1.0001,
                }),
                2 => {
                    let t = clock.advance(now, None);
                    Some(ClockTarget {
                        host_ticks: now,
                        frame: t.frame_at(now),
                        ratio: 0.999,
                    })
                }
                3 => Some(ClockTarget {
                    host_ticks: start,
                    frame: 0.0,
                    ratio: 1.01,
                }),
                4 => (i / 50 % 2 == 0).then_some(ClockTarget {
                    host_ticks: start,
                    frame: -2_000.0,
                    ratio: 1.0002,
                }),
                5 => {
                    let (h, f, r) = wild[(next() % wild.len() as u64) as usize];
                    Some(ClockTarget {
                        host_ticks: h,
                        frame: f,
                        ratio: r,
                    })
                }
                _ => Some(ClockTarget {
                    host_ticks: start,
                    frame: 0.0,
                    ratio: 1.0005,
                }),
            };
            let t = clock.advance(now, target);
            match target {
                Some(g) => out.push_str(&format!(
                    "adv {now} {} {:016x} {:016x}",
                    g.host_ticks,
                    g.frame.to_bits(),
                    g.ratio.to_bits()
                )),
                None => out.push_str(&format!("adv {now} none")),
            }
            out.push_str(&format!(
                " -> {} {} {:016x}\n",
                t.host_ticks,
                t.frame,
                t.ticks_per_frame.to_bits()
            ));
        }
    }
    out
}

#[test]
fn clock_matches_the_golden_vectors() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/clock_advance.txt"
    );
    let got = generate();
    if std::env::var_os("PARADISO_BLESS_GOLDEN").is_some() {
        std::fs::write(path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(path).expect("the golden file");
    for (n, (g, w)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(g, w, "line {}", n + 1);
    }
    assert_eq!(got.lines().count(), want.lines().count());
}
