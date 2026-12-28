// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Ways that change, and clocks that do half of what they should: how long
//! the client is without a time, and how long it says it is locked and is
//! wrong. The rules it goes by are in `docs/how-it-works.md`, "PTP by
//! address". Each case was a fault found in review on 2026-12-26; the
//! figure before is with it.

use super::*;

const US: i64 = 1_000;
const MS: i64 = 1_000_000;

/// What was seen of the client over a while.
#[derive(Default, Debug)]
struct Seen {
    /// Seconds without a time.
    without_s: f64,
    /// Seconds locked, and over 1 ms off.
    wrong_s: f64,
    /// The most it was off while locked.
    worst_ns: i64,
}

impl Routed {
    /// How far off the time given is from the clock followed.
    fn off(&self) -> Option<i64> {
        let followed = self.client.status().grandmaster()?;
        let given = self.client.clock()?.ptp_ns(self.now);
        self.servers
            .iter()
            .filter(|s| s.identity.clock == followed)
            .map(|s| given - s.time(self.now))
            .min_by_key(|off| off.abs())
    }

    fn see(&mut self, seconds: f64) -> Seen {
        let mut seen = Seen::default();
        let until = self.now + (seconds * 1e9) as i64;
        let step = TICK_NS as f64 / 1e9;
        while self.now < until {
            self.run(step);
            if !self.client.status().locked() {
                seen.without_s += step;
                continue;
            }
            let off = self.off().unwrap_or(0).abs();
            seen.worst_ns = seen.worst_ns.max(off);
            if off > MS {
                seen.wrong_s += step;
            }
        }
        seen
    }
}

/// Locked for a while, with a clock that runs 20 ppm off and a way that
/// wanders by 20 us.
fn settled(mut net: Routed) -> Routed {
    net.wander_ns = 20_000;
    for server in &mut net.servers {
        server.drift = 20e-6;
    }
    net.locks_to(0, 20.0);
    net.run(40.0);
    net
}

fn lengthened(from_us: i64, to_us: i64) -> (Routed, Seen) {
    let mut net = one();
    net.servers[0].path_ns = from_us * US;
    let mut net = settled(net);
    net.servers[0].path_ns = to_us * US;
    let seen = net.see(600.0);
    println!("way {from_us} -> {to_us} us: {seen:?} {:?}", net.states());
    (net, seen)
}

/// Before: locked and off by the whole change for 598 of 600 s.
#[test]
fn a_way_that_grows_past_10_ms_gives_no_time_and_is_said() {
    for (from, to) in [(300, 12_000), (9_000, 15_000), (300, 40_000)] {
        let (net, seen) = lengthened(from, to);
        assert!(seen.wrong_s < 3.0, "{from} -> {to}: {seen:?}");
        assert!(!net.client.status().locked());
        assert!(net.states()[0].contains("10 ms"), "{:?}", net.states());
    }
}

/// Before: up to 25 s locked and over 1 ms off.
#[test]
fn a_way_that_changes_within_10_ms_is_measured_again_at_once() {
    for (from, to) in [(300, 2_300), (300, 5_300), (300, 9_000), (5_000, 300)] {
        let (net, seen) = lengthened(from, to);
        assert!(net.follows(0), "{from} -> {to}: {:?}", net.states());
        assert!(net.off().unwrap().abs() < 100_000);
        assert!(seen.wrong_s < 3.0, "{from} -> {to}: {seen:?}");
        assert!(seen.without_s < 8.0, "{from} -> {to}: {seen:?}");
    }
}

/// A noisy way is no other way: the time stays, and so does the smallest
/// path delay.
#[test]
fn a_burst_of_queueing_is_ridden_out() {
    let mut net = settled(one());
    let mut without = 0.0;
    for _ in 0..20 {
        net.wander_ns = 4_000_000;
        without += net.see(2.0).without_s;
        net.wander_ns = 20_000;
        let seen = net.see(28.0);
        without += seen.without_s;
        assert!(net.follows(0));
        assert!(net.off().unwrap().abs() < 200_000, "{:?}", net.off());
    }
    println!("20 bursts: {without} s without");
    assert!(without < 40.0, "{without}");
}

fn stops_answering(net: &mut Routed, how: &str) {
    match how {
        "silent" => net.servers[0].mute = vec![ptp::DELAY_RESP],
        "refused" => {
            net.servers[0].refuse = vec![ptp::DELAY_RESP];
            net.servers[0].contracts[2] = None;
        }
        _ => {
            net.servers[0].refuse = vec![ptp::DELAY_RESP];
            net.servers[0].contracts[2] = None;
            let header = net.servers[0].header(ptp::SIGNALING, 0);
            let tlv = Tlv::Cancel {
                message_type: ptp::DELAY_RESP,
                maintain_request: false,
                maintain_grant: false,
            };
            let bytes = signaling::write(&header, identity(9), &[tlv]).unwrap();
            net.hand(&bytes, FIRST);
        }
    }
}

/// Before: locked for good on the path delay it had, 2.0 and 8.0 ms off
/// for 1195 of 1200 s once the way changed.
#[test]
fn a_path_delay_no_longer_measured_is_said_and_ends() {
    for how in ["silent", "refused", "cancelled"] {
        for to_us in [2_300, 8_300] {
            let mut net = settled(one());
            stops_answering(&mut net, how);
            net.run(30.0);
            // The way is as it was, and so is the time; and it is said.
            assert!(net.follows(0), "{how}: {:?}", net.states());
            assert!(
                net.states()[0].contains("path delay"),
                "{how}: {:?}",
                net.states()
            );
            net.servers[0].path_ns = to_us * US;
            let seen = net.see(1_200.0);
            println!("{how}, 300 -> {to_us} us: {seen:?} {:?}", net.states());
            assert!(seen.wrong_s < 3.0, "{how}, {to_us}: {seen:?}");
            assert!(!net.client.status().locked());
        }
        // And without a change, not for ever.
        let mut net = settled(one());
        stops_answering(&mut net, how);
        let seen = net.see(300.0);
        println!("{how}, the way unchanged: {seen:?}");
        assert!((160.0..200.0).contains(&seen.without_s), "{seen:?}");
        assert_eq!(seen.wrong_s, 0.0);
        // Back, it is used again.
        net.servers[0].mute.clear();
        net.servers[0].refuse.clear();
        net.locks_to(0, 25.0);
    }
}

fn half_dead(server: &mut Server, how: &str) {
    match how {
        "no Sync comes" => server.mute = vec![ptp::SYNC],
        "Sync refused" => server.refuse = vec![ptp::SYNC],
        "no Delay_Resp comes" => server.mute = vec![ptp::DELAY_RESP],
        "Delay_Resp refused" => server.refuse = vec![ptp::DELAY_RESP],
        "the way is too long" => server.path_ns = 15 * MS,
        other => panic!("{other}"),
    }
}

const HALF_DEAD: [&str; 5] = [
    "no Sync comes",
    "Sync refused",
    "no Delay_Resp comes",
    "Delay_Resp refused",
    "the way is too long",
];

/// Before: 900 of 900 s without a time where the Delay_Resps do not come.
#[test]
fn a_better_clock_that_gives_no_time_is_left_for_the_second() {
    for how in HALF_DEAD {
        for after_lock in [false, true] {
            let mut net = two();
            if after_lock {
                net.servers[0].most_s = 20;
                net = settled(net);
            }
            half_dead(&mut net.servers[0], how);
            let seen = net.see(900.0);
            println!(
                "better, {how}, after a lock {after_lock}: {seen:?} {:?}",
                net.states()
            );
            assert!(net.follows(1), "{how}: {:?}", net.states());
            assert!(seen.without_s < 25.0, "{how}, {after_lock}: {seen:?}");
            assert!(seen.wrong_s < 3.0, "{how}: {seen:?}");
            // It says why the better one is not used.
            assert!(
                !net.states()[0].contains("second choice"),
                "{:?}",
                net.states()
            );
            // Tried again and again, it costs the second nothing.
            assert_eq!(net.see(600.0).without_s, 0.0, "{how}");
            // Mended, it is followed again.
            net.servers[0].mute.clear();
            net.servers[0].refuse.clear();
            net.servers[0].path_ns = 300 * US;
            net.locks_to(0, 120.0);
        }
    }
}

/// Before: 1800 of 1800 s without a time.
#[test]
fn one_of_eight_that_answers_no_delay_req_costs_little() {
    let servers = (0..8u8)
        .map(|n| Server::new(Ipv4Addr::new(198, 51, 100, 1 + n), 20 + n, 100 + n))
        .collect();
    let mut net = Routed::new(servers);
    net.servers[0].mute = vec![ptp::DELAY_RESP];
    let seen = net.see(600.0);
    println!("one of eight: {seen:?}");
    assert!(net.follows(1), "{:?}", net.states());
    assert!(seen.without_s < 20.0, "{seen:?}");
}

/// Before: 300 of 300 s from the start, 297 and 278 s after a lock.
#[test]
fn two_ways_to_one_clock_and_the_first_is_half_dead() {
    for how in HALF_DEAD {
        for after_lock in [false, true] {
            let mut second = Server::new(SECOND, 1, 128);
            second.sequence = 30_000;
            second.path_ns = 700 * US;
            let mut net = Routed::new(vec![Server::new(FIRST, 1, 128), second]);
            if after_lock {
                net.servers[0].most_s = 20;
                net = settled(net);
            }
            half_dead(&mut net.servers[0], how);
            let seen = net.see(300.0);
            println!(
                "same clock, {how}, after a lock {after_lock}: {seen:?} {:?}",
                net.states()
            );
            assert!(net.client.status().locked(), "{how}: {:?}", net.states());
            assert!(matches!(net.state(1), UnicastState::Followed { .. }));
            assert!(seen.without_s < 20.0, "{how}, {after_lock}: {seen:?}");
            assert!(seen.wrong_s < 3.0, "{how}: {seen:?}");
            // The two do not take turns.
            assert_eq!(net.see(600.0).without_s, 0.0, "{how}");
            assert_eq!(net.client.status().leader_contested, 0);
        }
    }
}

/// Before: 15 to 25 s locked and over 1 ms off; over 10 ms, for good.
#[test]
fn another_way_is_measured_afresh() {
    for to_us in [2_300, 5_300, 8_300, 12_300] {
        for own in [false, true] {
            let mut net = if own {
                let mut net = settled(one());
                net.servers[0].path_ns = to_us * US;
                net.servers[0].contracts = [None; 3];
                net.client.address_changed(net.now);
                net
            } else {
                let mut second = Server::new(SECOND, 1, 128);
                second.sequence = 30_000;
                second.path_ns = to_us * US;
                let mut net = settled(Routed::new(vec![Server::new(FIRST, 1, 128), second]));
                net.servers[0].running = false;
                net
            };
            let seen = net.see(600.0);
            println!("own address {own}, 300 -> {to_us} us: {seen:?}");
            assert!(seen.wrong_s < 0.1, "own {own}, {to_us}: {seen:?}");
            if to_us < 10_000 {
                assert!(net.client.status().locked());
                assert!(seen.without_s < 6.0, "own {own}, {to_us}: {seen:?}");
            }
        }
    }
}

/// Before: 11.0 s on average, 17.3 s at worst.
#[test]
fn a_second_clock_is_found_soon_while_the_first_gives_no_time() {
    let (mut worst, mut all) = (0.0f64, 0.0);
    for run in 0..20u64 {
        let mut net = two();
        net.seed = (run + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        net.servers[0].mute = vec![ptp::SYNC];
        net.servers[1].running = false;
        net.run(100.0 + run as f64);
        net.servers[1].restart();
        let took = net.locks_to(1, 100.0);
        worst = worst.max(took);
        all += took;
    }
    println!("mean {:.1} s, worst {worst:.1} s", all / 20.0);
    assert!(worst < 10.0, "{worst}");
}

/// A server on a busy computer reads its Delay_Reqs up to 2.6 ms late, so
/// the path delays spread by more than the lock's bound. The smallest is the
/// right one: a large one that came first is not confirmed by the next large
/// one. Before that was so: up to 1.1 ms off, now and then for good.
#[test]
fn path_delays_that_spread_settle_on_the_smallest() {
    let (mut without, mut worst) = (0.0, 0);
    for seed in 1..=6u64 {
        let config = ClockConfig {
            sequence_seed: seed,
            ..config_for(&[IpAddr::V4(FIRST)])
        };
        let mut net = Routed::with(vec![Server::new(FIRST, 1, 128)], config);
        net.servers[0].late_ns = 2_600_000;
        net.wander_ns = 20_000;
        net.locks_to(0, 20.0);
        let at_first = net.see(20.0);
        let later = net.see(300.0);
        without += at_first.without_s + later.without_s;
        worst = worst.max(later.worst_ns);
    }
    println!("6 starts: {without:.1} s without a time, then {worst} ns off at most");
    assert!(without < 20.0, "{without}");
    assert!(worst < 500_000, "{worst}");
}

/// Loss makes the gaps between Announces longer, and the time-out grew with
/// them. Before: called locked for 8.7 s here, and over 15 s in a long random
/// run, after the clock had stopped leading.
#[test]
fn a_clock_that_stops_is_not_called_locked_for_longer_after_loss() {
    for seed in 1..=10u64 {
        let mut net = one();
        net.seed = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut net = settled(net);
        net.lossy = 3;
        net.run(60.0);
        net.lossy = 0;
        net.run(3.0);
        assert!(net.follows(0));
        net.servers[0].leads = false;
        let locked_s = 40.0 - net.see(40.0).without_s;
        println!("stops leading after loss: locked for {locked_s:.1} s more");
        assert!(locked_s < 7.5, "{locked_s}");
    }
}

/// Half of what one direction alone takes longer is in the time, unseen; no
/// more than that.
#[test]
fn of_a_change_in_one_direction_half_stays() {
    for back_us in [1_300, 4_300, 8_300, 25_300] {
        let mut net = settled(one());
        net.servers[0].back_ns = Some(back_us * US);
        let seen = net.see(300.0);
        println!("back 300 -> {back_us} us: {seen:?} {:?}", net.states());
        let half = (back_us - 300) * US / 2;
        if back_us < 20_000 {
            assert!(net.client.status().locked());
            let off = net.off().unwrap().abs();
            assert!((off - half).abs() < 100_000, "{off}");
        } else {
            assert!(!net.client.status().locked());
        }
        // One within the lock's bound, 1 ms, is in it whole at first.
        assert!(seen.worst_ns < (half + 200_000).max(1_100_000), "{seen:?}");
    }
}

/// Hours in which the ways change by up to 9 ms again and again, with loss,
/// noise, restarts and other addresses. Before, in 60 runs of 2 h: up to
/// 8.9 ms off while locked, and over 1 ms in 11,139 s of 432,000; with the
/// rules but without [`crate::follower`]'s tracking 3.9 ms, and 792 s.
#[test]
fn long_random_runs_over_ways_that_change() {
    let runs = std::env::var("ANYWAY_STREAM_UNICAST_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(2u64);
    let mut all = Seen::default();
    let (mut seconds, mut there_s, mut missing_s) = (0.0, 0.0, 0.0);
    for run in 1..=runs {
        let mut net = two();
        net.seed = run.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        net.wander_ns = 100_000;
        for server in &mut net.servers {
            server.drift = 30e-6;
        }
        for _ in 0..720 {
            let n = net.random(2) as usize;
            match net.random(14) {
                0 | 1 => net.servers[n].running = false,
                2..=5 => {
                    for server in net.servers.iter_mut().filter(|s| !s.running) {
                        server.restart();
                    }
                }
                6 => net.servers[n].leads = !net.servers[n].leads,
                7 => net.lossy = [0, 0, 50, 10, 5][net.random(5) as usize],
                8 => net.servers[n].most_s = [1, 5, 20, 60, 300][net.random(5) as usize],
                9 => net.servers[n].restart(),
                10 => net.servers[n].path_ns = 200 * US + net.random(9_000) as i64 * US,
                11 => {
                    net.client.address_changed(net.now);
                    for server in &mut net.servers {
                        server.contracts = [None; 3];
                    }
                }
                12 => net.wander_ns = [20_000, 100_000, 400_000][net.random(3) as usize],
                _ => {}
            }
            let there = net.servers.iter().any(|s| s.running && s.leads);
            let seen = net.see(10.0);
            seconds += 10.0;
            if there {
                there_s += 10.0;
                missing_s += seen.without_s;
            }
            all.wrong_s += seen.wrong_s;
            all.worst_ns = all.worst_ns.max(seen.worst_ns);
        }
    }
    println!(
        "{runs} runs, {seconds} s: {:.1} s wrong, worst {:.3} ms; a clock there {there_s} s, \
         without a time then {missing_s:.0} s",
        all.wrong_s,
        all.worst_ns as f64 / 1e6
    );
    assert!(all.wrong_s < seconds / 2_000.0, "{all:?}");
    assert!(all.worst_ns < 3 * MS, "{all:?}");
}

/// A better clock whose way is about as long as is taken, beside a good one.
/// Before: 213 of 3600 s without a time, 56 losses of the lock.
#[test]
fn a_better_clock_at_the_limit_does_not_take_turns() {
    for (way_us, noise_us) in [(10_100, 20), (10_500, 20), (10_900, 300), (9_900, 300)] {
        let mut net = two();
        net.servers[0].path_ns = way_us * US;
        net.wander_ns = noise_us as u64 * 1_000;
        for server in &mut net.servers {
            server.drift = 20e-6;
        }
        net.run(120.0);
        let without_s = net.see(1_200.0).without_s;
        println!("better one {way_us} us away, noise {noise_us} us: {without_s:.1} s without");
        assert!(without_s < 5.0, "{way_us} us: {without_s} s");
    }
}

/// What is given over ways that change several times, or creep, at three
/// rates of Syncs, from four moments each: the most time wrong by over 1 ms,
/// and the most it was wrong by.
fn while_changing(sync_log: i8, way: impl Fn(f64) -> i64) -> Seen {
    let mut most = Seen::default();
    for moment in 0..4u64 {
        let mut net = one();
        net.seed = (moment + 5).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        net.servers[0].log[Service::Sync as usize] = Some(sync_log);
        net.servers[0].path_ns = way(0.0) * US;
        net.servers[0].drift = 20e-6;
        net.wander_ns = 20_000;
        net.run(90.0 + moment as f64 * 0.137);
        let mut seen = Seen::default();
        for step in 0..4_000 {
            net.servers[0].path_ns = way(f64::from(step) / 100.0) * US;
            let now = net.see(0.01);
            seen.without_s += now.without_s;
            seen.wrong_s += now.wrong_s;
            seen.worst_ns = seen.worst_ns.max(now.worst_ns);
        }
        most.without_s = most.without_s.max(seen.without_s);
        most.wrong_s = most.wrong_s.max(seen.wrong_s);
        most.worst_ns = most.worst_ns.max(seen.worst_ns);
    }
    most
}

/// Before, at 8 Syncs a second: creeping, up to 7.6 ms off, and over 1 ms for
/// 16 s; twice 1.5 ms, 4.4 ms.
#[test]
fn a_way_that_creeps_or_changes_twice_is_followed() {
    let creep = |step_us: i64, every: f64| {
        move |at: f64| 300 + step_us * ((at / every) as i64).min(8_100 / step_us)
    };
    let twice = |at: f64| 300 + 1_500 * (i64::from(at >= 5.0) + i64::from(at >= 6.0));
    for log in [0, -3, -4] {
        for (name, seen, most_ns) in [
            (
                "0.9 ms every 2 s",
                while_changing(log, creep(900, 2.0)),
                3_500_000,
            ),
            (
                "0.3 ms every 1 s",
                while_changing(log, creep(300, 1.0)),
                3_000_000,
            ),
            ("twice 1.5 ms", while_changing(log, twice), 2_000_000),
        ] {
            println!("Sync 2^{log} s, {name}: {seen:?}");
            assert!(seen.worst_ns < most_ns, "2^{log} s, {name}: {seen:?}");
        }
    }
}

/// One change is right as it was, at every rate.
#[test]
fn one_change_is_right_at_every_rate_of_syncs() {
    for log in [0, -3, -4] {
        for (from, to) in [(300, 3_300), (300, 8_300)] {
            let seen = while_changing(log, |at| if at < 5.0 { from } else { to });
            println!("Sync 2^{log} s, {from} -> {to} us: {seen:?}");
            assert!(seen.wrong_s < 0.1, "2^{log} s, {from} -> {to}: {seen:?}");
            assert!(seen.without_s < 12.0, "{seen:?}");
        }
    }
}

/// This side's own line is busy for ten seconds: its Delay_Reqs wait 6 ms,
/// the Syncs do not. That is not another way, and the time stays.
#[test]
fn delay_reqs_held_up_alone_move_no_time() {
    let mut net = settled(one());
    net.servers[0].back_ns = Some(300 * US);
    for _ in 0..10 {
        net.servers[0].path_ns = 6_300 * US;
        let busy = net.see(10.0);
        net.servers[0].path_ns = 300 * US;
        let after = net.see(30.0);
        assert_eq!(busy.without_s + after.without_s, 0.0);
        assert!(
            busy.worst_ns.max(after.worst_ns) < 200_000,
            "{busy:?} {after:?}"
        );
    }
}

/// A busy line towards this side holds the Syncs up for a second, and nothing
/// else. That makes the way of an exchange look longer, not shorter, and the
/// time stays, however few the Syncs are; the lock may go while they are late
/// by more than it allows. Before: 0.95 to 2 ms off for a second or more, and
/// at one Sync a second 7 s without a time for each time.
#[test]
fn syncs_held_up_for_a_second_move_no_time() {
    for log in [0, -1, -3, -4] {
        for held_us in [600, 1_200, 1_900, 2_100, 4_000] {
            let mut all = Seen::default();
            for moment in 0..8u64 {
                let mut net = one();
                net.seed = (moment + 5).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                net.servers[0].log[Service::Sync as usize] = Some(log);
                net.servers[0].path_ns = 3_000 * US;
                net.servers[0].drift = 20e-6;
                net.wander_ns = 20_000;
                net.run(60.0 + moment as f64 * 0.137);
                net.servers[0].back_ns = Some((3_000 + held_us) * US);
                let held = net.see(1.2);
                net.servers[0].back_ns = None;
                let after = net.see(28.0);
                all.without_s += held.without_s + after.without_s;
                all.wrong_s += held.wrong_s + after.wrong_s;
                all.worst_ns = all.worst_ns.max(held.worst_ns).max(after.worst_ns);
            }
            println!("Sync 2^{log} s, held up by {held_us} us, 8 times: {all:?}");
            // At 16 a second, late ones fill the window the lock is claimed on
            // within the second, and the time follows them for a moment.
            let (most_ns, wrong_s) = if log == -4 {
                (1_300_000, 0.5)
            } else {
                (100_000, 0.0)
            };
            assert!(all.worst_ns < most_ns, "2^{log} s, {held_us} us: {all:?}");
            assert!(all.wrong_s <= wrong_s, "2^{log} s, {held_us} us: {all:?}");
            assert!(all.without_s < 14.0, "2^{log} s, {held_us} us: {all:?}");
        }
    }
}

/// A clock that answers a Delay_Req only every 16 s, and an oscillator that
/// warms and cools: what an exchange of minutes ago says is not stretched to
/// now. Before: 137 of 3600 s without a time at one Sync a second.
#[test]
fn seldom_answers_cost_no_lock() {
    for log in [0, -3] {
        let mut net = one();
        net.servers[0].log[Service::Sync as usize] = Some(log);
        net.servers[0].log[Service::DelayResp as usize] = Some(4);
        net.wander_ns = 1_000_000;
        net.run(120.0);
        let mut all = Seen::default();
        let mut moved = 0.0;
        for step in 0..36_000 {
            // 10 ppm one way, then the other, every 120 s.
            moved += if step / 1_200 % 2 == 0 {
                1_000.0
            } else {
                -1_000.0
            };
            net.servers[0].offset_ns = moved as i64;
            let seen = net.see(0.1);
            all.without_s += seen.without_s;
            all.wrong_s += seen.wrong_s;
            all.worst_ns = all.worst_ns.max(seen.worst_ns);
        }
        println!("Sync 2^{log} s, an answer every 16 s: {all:?}");
        assert_eq!((all.without_s, all.wrong_s), (0.0, 0.0), "2^{log} s");
    }
}

/// At rest the time does not depend on how far the two oscillators are apart.
/// Before: 49 us off (rms) at 100 ppm and one Sync a second, 15 us at 8.
#[test]
fn at_rest_the_drift_is_not_in_the_time() {
    for log in [0, -3] {
        for ppm in [-100, -20, 0, 20, 100] {
            let mut net = one();
            net.servers[0].log[Service::Sync as usize] = Some(log);
            net.servers[0].drift = f64::from(ppm) * 1e-6;
            net.wander_ns = 5_000;
            net.run(60.0);
            let seen = net.see(120.0);
            println!("Sync 2^{log} s, {ppm} ppm apart: {seen:?}");
            assert_eq!(seen.without_s, 0.0);
            assert!(seen.worst_ns < 12_000, "2^{log} s, {ppm} ppm: {seen:?}");
        }
    }
}

/// Before: locked at once and 5.9 ms off, or 9.4, for up to 1.5 s.
#[test]
fn a_way_that_was_too_long_and_is_short_again_starts_in_doubt() {
    for (from, to) in [(12_000, 300), (19_000, 300), (11_000, 8_000)] {
        let mut most = Seen::default();
        for moment in 0..8u64 {
            let mut net = settled(one());
            net.servers[0].path_ns = from * US;
            net.run(30.0 + moment as f64 * 0.137);
            net.servers[0].path_ns = to * US;
            let seen = net.see(15.0);
            assert!(net.follows(0));
            most.wrong_s = most.wrong_s.max(seen.wrong_s);
            most.without_s = most.without_s.max(seen.without_s);
        }
        println!("{from} -> {to} us: at most {most:?}");
        assert_eq!(most.wrong_s, 0.0, "{from} -> {to}");
        assert!(most.without_s < 6.0, "{most:?}");
    }
}

/// The better clock was barred again and again; now it is good, and the only
/// one. Before: 28 s without a time on average, 56 s at worst.
#[test]
fn a_barred_clock_that_is_the_only_one_left_is_heard() {
    for how in [
        "no Sync comes",
        "no Delay_Resp comes",
        "the way is too long",
    ] {
        let mut worst = 0.0f64;
        for moment in 0..5 {
            let mut net = settled(two());
            half_dead(&mut net.servers[0], how);
            net.run(250.0 + f64::from(moment) * 11.3);
            net.servers[0].mute.clear();
            net.servers[0].path_ns = 300 * US;
            net.servers[1].running = false;
            // Its last Announce holds for 6 s, and is no fault of the bar.
            worst = worst.max(net.see(70.0).without_s);
            assert!(net.follows(0));
        }
        println!("{how}, then the only one: {worst:.1} s without at worst");
        assert!(worst < 8.0, "{how}: {worst}");
    }
    // Two that both give none do not take turns by the second.
    let mut net = two();
    for server in &mut net.servers {
        server.mute = vec![ptp::DELAY_RESP];
    }
    net.run(600.0);
    let asked = net.servers.iter().map(|s| s.requests.len()).sum::<usize>();
    println!("both without Delay_Resps, 600 s: {asked} services asked for");
    assert!(asked < 1_200, "{asked}");
}

/// Queueing of up to 4 ms each way, with no change of the way: the lock
/// stays, though the time may be off by as much as the queues differ.
#[test]
fn an_evenly_noisy_way_costs_no_lock() {
    let mut all = Seen::default();
    for run in 1..=2u64 {
        let mut net = one();
        net.seed = run.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        net.servers[0].drift = 20e-6;
        net.wander_ns = 4_000_000;
        net.run(60.0);
        let seen = net.see(900.0);
        all.without_s += seen.without_s;
        all.wrong_s += seen.wrong_s;
        all.worst_ns = all.worst_ns.max(seen.worst_ns);
    }
    println!("noise 0 to 4 ms each way, 1800 s: {all:?}");
    assert!(all.without_s < 20.0, "{all:?}");
    assert!(all.worst_ns < 2_500_000, "{all:?}");
}

struct Silence;

impl crate::playout::FrameSource for Silence {
    fn read_frames(&mut self, _: u32, out: &mut [f32]) {
        out.fill(0.0);
    }
}

/// How often a player that goes by the client's clock jumps, over 150 s of a
/// way: blocks of 10 ms at 8 kHz, the last time given carried on while there is none.
fn jumps(way: impl Fn(f64) -> i64) -> u64 {
    let mut net = one();
    net.servers[0].drift = 20e-6;
    net.wander_ns = 50_000;
    net.run(60.0);
    let mut playout = crate::playout::Playout::new(1, 8_000, 8_000);
    let mut out = vec![0.0; 80];
    let (from, mut held, mut block) = (net.now, None, net.now);
    while net.now - from < 150 * S {
        net.servers[0].path_ns = way((net.now - from) as f64 / 1e9) * US;
        net.run(0.01);
        held = net.client.clock().or(held);
        let Some(model) = held else { continue };
        while block <= net.now {
            let frame = i128::from(model.ptp_ns(block) - 10 * MS) * 8_000;
            let second = i128::from(S);
            let (whole, part) = (frame.div_euclid(second), frame.rem_euclid(second));
            let target = (whole as u32, part as f64 / 1e9);
            playout.render(&mut Silence, target, &mut out);
            block += 10 * MS;
        }
    }
    playout.stats().resyncs
}

/// Before: 20 jumps in 20 minutes of a way that creeps, 25 of one that goes
/// to and fro by 1.5 ms.
#[test]
fn a_player_does_not_jump_as_the_way_changes() {
    let creeps = |at: f64| {
        let step = ((at % 60.0) / 2.0) as i64;
        300 + 900 * if step < 20 { step.min(9) } else { 0 }
    };
    let swings = |by: i64| move |at: f64| 300 + by * ((at / 10.0) as i64 % 2);
    let too_far = |at: f64| {
        if (20.0..90.0).contains(&at) {
            12_000
        } else {
            300
        }
    };
    for (name, jumped) in [
        ("creeps to 8.4 ms and back", jumps(creeps)),
        ("1.5 ms every 10 s", jumps(swings(1_500))),
        ("3 ms every 10 s", jumps(swings(3_000))),
        ("too far for 70 s", jumps(too_far)),
    ] {
        println!("a player, the way {name}: {jumped} jumps");
        assert_eq!(jumped, 0, "{name}");
    }
}
