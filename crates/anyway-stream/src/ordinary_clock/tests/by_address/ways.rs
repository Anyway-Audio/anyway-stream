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
            assert_eq!(net.client.status().master_contested, 0);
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
