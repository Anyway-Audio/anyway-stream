// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A measurement, not a check: how late a sending thread is woken for
//! its packet's time on this machine, to choose the lateness at which a
//! sender gives its backlog up (`send_session.rs`, `RESYNC_NS`) from
//! figures and not from a guess.
//!
//! It waits as [`SendSession::send_next`](anyway_stream::send_session::SendSession::send_next)
//! does: for each packet, [`net::sleep_until`] its time on the local
//! clock, the times one packet time apart from a fixed start, so that a
//! late wake leaves the next packets due at once (the backlog a sender
//! then sends back to back). Nothing is sent and no audio is made: the
//! wake alone is measured, which is the least a sender can be late by.
//!
//! Every combination is run, one after another, of:
//! * the packet time: 1 ms, 250 µs, 125 µs;
//! * the machine: idle, and with one busy thread a processor (started
//!   here, at ordinary priority);
//! * the thread: asking for real-time scheduling as a host does
//!   ([`realtime::promote_current_thread`]; the line says whether it was
//!   granted), and not asking (what a refusal leaves).
//!
//! For each it prints one line: the platform, the case, the wakes
//! measured, the lateness at p50, p99, p99.9 and the worst, how many
//! wakes were later than AES67-2023 clause 7.5's limit (17 packet times,
//! at most 17 ms) and than 100 ms (today's threshold), and the longest
//! backlog, in packets.
//!
//! Ignored: 12 cases of 10 minutes are two hours. By hand, in release,
//! on a machine doing nothing else for the idle cases:
//!
//! `cargo test --release -p anyway-stream --test wake_lateness -- --ignored --nocapture`
//!
//! `ANYWAY_STREAM_WAKE_SECONDS` sets the seconds a case (default 600);
//! `ANYWAY_STREAM_WAKE_CASES` picks cases by the words in their names,
//! separated by commas, each of which must be in the name (`1000us`,
//! `250us`, `125us`, `idle`, `loaded`, `asked`, `not-asked`): for
//! example `125us,loaded`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyway_stream::{net, realtime};

/// The lateness below which `sorted` holds `per_mille` thousandths of
/// its wakes, ns.
fn quantile(sorted: &[u32], per_mille: usize) -> u32 {
    let at = (sorted.len() * per_mille).div_ceil(1000);
    sorted[at.clamp(1, sorted.len()) - 1]
}

/// AES67-2023 clause 7.5's limit for a packet time, ns: 17 packet times,
/// 17 ms at most.
fn limit_ns(packet_ns: i64) -> i64 {
    (17 * packet_ns).min(17_000_000)
}

struct Measured {
    realtime: bool,
    /// Each wake's lateness, ns (0 when on time; saturating).
    late: Vec<u32>,
    /// The most packets due at one wake beyond the one waited for.
    backlog: i64,
}

/// Waits for each packet's time for `seconds`, on a thread of its own.
fn measure(packet_ns: i64, seconds: u64, ask: bool) -> Measured {
    std::thread::spawn(move || {
        let realtime = ask
            && realtime::promote_current_thread(
                packet_ns as u64,
                (packet_ns / 6).max(20_000) as u64,
            );
        let packets = (seconds as i64 * 1_000_000_000 / packet_ns) as usize;
        let mut late = Vec::with_capacity(packets);
        let mut backlog = 0;
        let start = net::local_now_ns() + 10_000_000;
        for k in 0..packets as i64 {
            let due = start + k * packet_ns;
            net::sleep_until(due);
            let by = (net::local_now_ns() - due).max(0);
            backlog = backlog.max(by / packet_ns);
            late.push(u32::try_from(by).unwrap_or(u32::MAX));
        }
        Measured {
            realtime,
            late,
            backlog,
        }
    })
    .join()
    .expect("the measuring thread")
}

/// One busy thread a processor until dropped.
struct Load {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<u64>>,
}

impl Load {
    fn start() -> Load {
        let stop = Arc::new(AtomicBool::new(false));
        let count = std::thread::available_parallelism().map_or(4, usize::from);
        let threads = (0..count)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut x = 1u64;
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..10_000 {
                            x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005) + 1);
                        }
                    }
                    x
                })
            })
            .collect();
        Load { stop, threads }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[test]
fn the_quantiles_are_taken_from_the_sorted_wakes() {
    let sorted: Vec<u32> = (1..=1000).collect();
    assert_eq!(quantile(&sorted, 500), 500);
    assert_eq!(quantile(&sorted, 990), 990);
    assert_eq!(quantile(&sorted, 999), 999);
    assert_eq!(quantile(&sorted, 1000), 1000);
    assert_eq!(quantile(&[7], 500), 7);
    assert_eq!(quantile(&[1, 2, 3], 999), 3);
    assert_eq!(limit_ns(1_000_000), 17_000_000);
    assert_eq!(limit_ns(125_000), 2_125_000);
    assert_eq!(limit_ns(4_000_000), 17_000_000);
    // A short run measures what it says: a wake is never early.
    let m = measure(1_000_000, 1, false);
    assert_eq!(m.late.len(), 1000);
    assert!(!m.realtime);
}

#[test]
#[ignore = "a measurement of two hours: run by hand in release, see the file's head"]
fn how_late_a_sending_thread_is_woken() {
    let seconds = std::env::var("ANYWAY_STREAM_WAKE_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let only = std::env::var("ANYWAY_STREAM_WAKE_CASES").unwrap_or_default();
    let only: Vec<&str> = only.split(',').filter(|w| !w.is_empty()).collect();
    let processors = std::thread::available_parallelism().map_or(0, usize::from);
    println!(
        "wake lateness: {} {} ({processors} processors), {seconds} s a case",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    for packet_us in [1000_i64, 250, 125] {
        for loaded in [false, true] {
            for ask in [true, false] {
                let name = format!(
                    "{packet_us}us {} {}",
                    if loaded { "loaded" } else { "idle" },
                    if ask { "asked" } else { "not-asked" }
                );
                let words: Vec<&str> = name.split(' ').collect();
                if !only.iter().all(|w| words.contains(w)) {
                    continue;
                }
                let packet_ns = packet_us * 1000;
                let load = loaded.then(Load::start);
                let mut m = measure(packet_ns, seconds, ask);
                drop(load);
                m.late.sort_unstable();
                let over = |ns: i64| m.late.iter().filter(|&&l| i64::from(l) > ns).count();
                println!(
                    "{} {} packet_us={packet_us} load={} realtime={} wakes={} p50_us={:.1} \
                     p99_us={:.1} p99.9_us={:.1} worst_us={:.1} over_7.5_limit={} \
                     (limit_us={}) over_100ms={} longest_backlog_packets={}",
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    if loaded { "loaded" } else { "idle" },
                    match (ask, m.realtime) {
                        (true, true) => "granted",
                        (true, false) => "refused",
                        (false, _) => "not-asked",
                    },
                    m.late.len(),
                    f64::from(quantile(&m.late, 500)) / 1e3,
                    f64::from(quantile(&m.late, 990)) / 1e3,
                    f64::from(quantile(&m.late, 999)) / 1e3,
                    f64::from(quantile(&m.late, 1000)) / 1e3,
                    over(limit_ns(packet_ns)),
                    limit_ns(packet_ns) / 1000,
                    over(100_000_000),
                    m.backlog,
                );
            }
        }
    }
}
