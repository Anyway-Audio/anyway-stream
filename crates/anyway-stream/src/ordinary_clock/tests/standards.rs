// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One test for each requirement of IEEE 1588-2019 (as amended) and SMPTE
//! ST 2059-2:2021 that the conformance statements had as not met or not
//! shown, named by its clause.

use super::*;
use crate::follower::ST2059_2_LOG_SYNC_INTERVAL;
use crate::ptp_management::DataSets;

const S: i64 = 1_000_000_000;

fn started(config: ClockConfig, epoch_s: i64) -> OrdinaryClock {
    OrdinaryClock::new(config, ClockModel::fixed(0, epoch_s * S))
}

fn strict(last: u8, priority1: u8) -> ClockConfig {
    ClockConfig {
        election: Election::STANDARD,
        profile: PtpProfile::Aes67Defaults,
        ..config(last, true, priority1)
    }
}

/// An Announce of a clock off the network, stating `log`.
fn announce_at(last: u8, priority1: u8, sequence: u16, log: i8) -> Vec<u8> {
    let bytes = foreign_announce(last, priority1, sequence);
    let (mut header, message) = ptp::parse(&bytes).unwrap();
    header.log_interval = log;
    ptp::write(&header, &message).unwrap()
}

fn polled(clock: &mut OrdinaryClock, from: i64, to: i64) -> Option<i64> {
    (from..to).step_by(10_000_000).find(|&now| {
        clock.poll(now);
        clock.status().role == Role::Leader
    })
}

/// 7.6.2.4: every value of priority2 is announced, and the lower wins
/// between clocks alike in priority1 and quality, whatever their identities.
#[test]
fn priority2_is_announced_and_decides_between_clocks_alike() {
    for priority2 in [0, 1, 127, 255] {
        let config = ClockConfig {
            priority2,
            ..config(1, true, 100)
        };
        let clock = started(config, 1_000);
        assert_eq!(clock.own_announce().priority2, priority2);
        assert_eq!(clock.data_sets(0).default.priority2, priority2);
    }
    let with = |last, priority2| {
        let config = ClockConfig {
            priority2,
            ..config(last, true, 100)
        };
        started(config, 1_000)
    };
    // The lower identity (1) leads at equal priority2, not at a higher one.
    for (first, leader) in [(128, 0), (129, 1)] {
        let mut network = Network::new(vec![with(1, first), with(2, 128)]);
        network.run(40.0);
        assert_eq!(network.role(leader), Role::Leader, "priority2 {first}");
        assert_eq!(network.role(1 - leader), Role::Follower);
    }
}

/// 9.3.2.3 b: a leader weighed and not chosen has to qualify afresh once
/// the one followed is gone. Kept, it is followed at once.
#[test]
fn under_the_standard_election_a_leader_not_chosen_leaves_no_record() {
    let next = |election| {
        let mut follower = Follower::with_profile(0, identity(9), PtpProfile::Aes67Defaults);
        follower.set_keeps_records(election);
        for sequence in 0..6u16 {
            let now = i64::from(sequence) * S;
            follower.handle_message(&foreign_announce(1, 10, sequence), now);
            follower.handle_message(&foreign_announce(2, 20, sequence), now + 1);
        }
        let first = follower.status().leader.expect("one is followed");
        assert_eq!(first.clock, foreign_identity(1));
        follower.leave_leader(5 * S + 2);
        follower.status().leader.map(|m| m.clock)
    };
    assert_eq!(next(true), Some(foreign_identity(2)));
    assert_eq!(next(false), None);
}

/// 9.2.6.12: with its leader lost, a strict clock that may serve does, even
/// where a second leader that it had weighed is there; it follows that one
/// when it has qualified again.
#[test]
fn under_the_standard_election_a_clock_serves_when_its_leader_is_lost() {
    let mut clock = started(strict(5, 200), 1_000);
    let mut sequence = 0;
    let mut hear = |clock: &mut OrdinaryClock, now: i64, both: bool| {
        sequence += 1;
        if both {
            clock.handle_message(&announce_at(1, 10, sequence, 1), now);
        }
        clock.handle_message(&announce_at(2, 20, sequence, 1), now + 1);
    };
    let mut now = 0;
    while now < 20 * S {
        hear(&mut clock, now, true);
        assert_eq!(polled(&mut clock, now + 2, now + 2 * S), None);
        now += 2 * S;
    }
    // The first is gone; the second goes on until the time-out, then stops.
    let mut served = None;
    while served.is_none() && now < 40 * S {
        if now < 24 * S {
            hear(&mut clock, now, false);
        }
        served = polled(&mut clock, now + 2, now + 2 * S);
        now += 2 * S;
    }
    // Three intervals of 2 s after its last Announce at 18 s, and up to one.
    let served = served.expect("it serves");
    assert!((24 * S..26 * S + S / 10).contains(&served), "{served}");
    for _ in 0..2 {
        hear(&mut clock, now, false);
        now += 2 * S;
    }
    assert_eq!(clock.status().role, Role::Follower);
}

/// 9.5.3 b: an Announce from a new leader is discarded while the list is
/// full; the room comes back as the records' windows end.
#[test]
fn under_the_standard_election_a_full_list_discards_a_new_leader() {
    let followed = |keeps, at: i64| {
        let mut follower = Follower::with_profile(0, identity(9), PtpProfile::Aes67Defaults);
        follower.set_keeps_records(keeps);
        for last in 20..36 {
            follower.handle_message(&foreign_announce(last, 50, 1), i64::from(last));
        }
        for sequence in 0..2u16 {
            let now = at + i64::from(sequence) * S;
            follower.handle_message(&foreign_announce(1, 10, sequence), now);
        }
        follower.status().leader.is_some()
    };
    assert!(followed(true, S), "the oldest gives way");
    assert!(!followed(false, S), "the list is full");
    // The records state 1 s: their windows are 4 s.
    assert!(followed(false, 5 * S));
}

/// I.3.3 and 9.2.6.12: with the option of 17.8 off, a leader is lost three
/// of this clock's own intervals (2 s) after its last Announce and a random
/// part of up to one more, whatever interval the leader states.
#[test]
fn under_the_standard_election_a_time_out_counts_the_clocks_own_interval() {
    let lost_after = |election, stated, seed: u64| {
        let config = ClockConfig {
            election,
            sequence_seed: seed,
            identity: identity(100 + seed as u8),
            ..strict(5, 200)
        };
        let mut clock = started(config, 1_000);
        for sequence in 0..12u16 {
            let now = i64::from(sequence) * S;
            clock.handle_message(&announce_at(1, 10, sequence, stated), now);
            clock.poll(now + 1);
        }
        assert_eq!(clock.status().role, Role::Follower);
        polled(&mut clock, 11 * S, 60 * S).expect("it serves") - 11 * S
    };
    for stated in [0, 1, 3] {
        for seed in 1..9 {
            let after = lost_after(Election::STANDARD, stated, seed);
            assert!((6 * S..=8 * S + S / 50).contains(&after), "{after}");
        }
    }
    // With the option, the leader's: 1 s.
    let option = Election::STANDARD.with_stated_interval(true);
    let after = lost_after(option, 0, 1);
    assert!((3 * S..=4 * S + S / 50).contains(&after), "{after}");
}

/// 9.3.2.4.5: the same for the window a leader qualifies in: four of this
/// clock's own intervals (8 s).
#[test]
fn under_the_standard_election_the_window_is_four_of_the_clocks_own_intervals() {
    let qualifies = |election, gap: i64| {
        let config = ClockConfig {
            election,
            ..strict(5, 200)
        };
        let mut clock = started(config, 1_000);
        for sequence in 0..2u16 {
            let now = i64::from(sequence) * gap;
            clock.handle_message(&announce_at(1, 10, sequence, 4), now);
        }
        clock.status().role == Role::Follower
    };
    assert!(qualifies(Election::STANDARD, 8 * S));
    assert!(!qualifies(Election::STANDARD, 8 * S + 1));
    assert!(qualifies(
        Election::STANDARD.with_stated_interval(true),
        16 * S
    ));
}

/// 9.2.6.12: a clock that starts serves when its receipt time-out ends, and
/// no two at the same moment.
#[test]
fn under_the_standard_election_a_clock_that_starts_listens_for_its_receipt_time_out() {
    let mut starts = Vec::new();
    for last in 1..9 {
        let intervals = PortIntervals {
            log_announce_interval: Some(0),
            announce_receipt_timeout: Some(2),
            ..PortIntervals::default()
        };
        let config = ClockConfig {
            intervals,
            sequence_seed: u64::from(last),
            ..strict(last, 200)
        };
        let from = polled(&mut started(config, 1_000), 0, 20 * S).expect("it serves");
        assert!((2 * S..=3 * S + S / 50).contains(&from), "{from}");
        starts.push(from);
        let floored = ClockConfig {
            election: Election::ANYWAY,
            ..config
        };
        let from = polled(&mut started(floored, 1_000), 0, 20 * S).expect("it serves");
        assert!((6 * S..6 * S + S / 50).contains(&from), "{from}");
    }
    starts.dedup();
    assert!(starts.len() > 1, "{starts:?}");
}

/// 9.5.11.2 and ST 2059-2 6.5.3: a leader that answers and allows one
/// Delay_Req in 32 s is asked no more often, though no path delay could be
/// taken from its answers.
#[test]
fn under_the_standard_election_delay_reqs_keep_to_the_interval_without_a_path_delay() {
    let asked = |election| {
        let config = ClockConfig {
            election,
            ..config(5, false, 128)
        };
        let mut clock = started(config, 1_000);
        let mut sent = 0;
        for step in 0..32_000i64 {
            let now = step * 125_000_000;
            let sequence = step as u16;
            if step % 8 == 0 {
                clock.handle_message(&announce_at(1, 10, sequence, 0), now);
            }
            let sync = Header {
                message_type: ptp::SYNC,
                domain: 0,
                flags: 0,
                correction: 0,
                source: PortIdentity {
                    clock: foreign_identity(1),
                    port: 1,
                },
                sequence_id: sequence,
                log_interval: -3,
            };
            let bytes = ptp::write(&sync, &Message::Sync { origin_ns: now }).unwrap();
            clock.handle_message(&bytes, now + 50_000);
            for transmit in clock.poll(now + 60_000) {
                let Some(report @ Sent::DelayReq(asked)) = transmit.report else {
                    continue;
                };
                sent += 1;
                clock.sent(report, now + 60_000);
                let reply = Header {
                    message_type: ptp::DELAY_RESP,
                    sequence_id: asked,
                    log_interval: 5,
                    ..sync
                };
                // A second off: no path has such a delay.
                let message = Message::DelayResp {
                    receive_ns: now + S,
                    requesting: identity(5),
                };
                clock.handle_message(&ptp::write(&reply, &message).unwrap(), now + 100_000);
            }
        }
        assert_eq!(clock.follower.status().path_delay_ns, None);
        sent
    };
    // 4,000 s: 125 at one in 32 s; at most 1/0.9 of that and the spread.
    let strict = asked(Election::STANDARD);
    assert!((90..=165).contains(&strict), "{strict}");
    assert!(asked(Election::ANYWAY) > 3_000);
}

/// What a clock says over the end of the UTC day before `day` (days since
/// 1970), from 13 h before to 1 h after: the second, from that midnight, and
/// the offset and flags, at each change. The host's clock is `behind` s
/// behind this one's; `host` gives, for a second by the host's clock, the
/// leap second it knows of and its offset.
fn said_over_midnight(
    day: i64,
    behind: i64,
    host: impl Fn(i64) -> (Option<i16>, i16),
) -> Vec<(i64, (i16, u16))> {
    let midnight = day * DAY_NS + 37 * S;
    let config = ClockConfig {
        utc_offset_valid: true,
        ..config(1, true, 100)
    };
    let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, midnight - 13 * 3_600 * S));
    let mut said: Vec<(i64, (i16, u16))> = Vec::new();
    for second in 0..14 * 3_600 {
        let (now, past) = (second * S, second - 13 * 3_600);
        // As the service does, once a second.
        let (by, offset) = host(past - behind);
        let in_ns = (behind - past) * S;
        clock.set_known_leap(by.map(|by| HostLeap { by, in_ns }), now);
        clock.set_known_utc_offset(Some(offset));
        for transmit in clock.poll(now) {
            if let Ok((header, Message::Announce(a))) = ptp::parse(&transmit.bytes) {
                let entry = (a.utc_offset, header.flags);
                if said.last().is_none_or(|&(_, last)| last != entry) {
                    said.push((past, entry));
                }
            }
        }
    }
    said
}

const VALID: u16 = FLAG_PTP_TIMESCALE | FLAG_UTC_OFFSET_VALID;

/// 9.4 and 8.2.4.4: a leap second the host knows of is announced from 12 h
/// before its midnight, and the offset changes with it, within two Announce
/// intervals, both in one Announce; a host late to know changes nothing
/// back, and one whose clock is some way off this one's changes nothing.
#[test]
fn a_leap_second_the_host_knows_of_is_announced_and_made() {
    for (by, flag, after) in [(1, FLAG_LEAP61, 38), (-1, FLAG_LEAP59, 36)] {
        // The host reads the new offset a minute late, or at once.
        for (behind, late) in [(0, 60), (30, 60), (30, 0), (100, 0), (-30, 60), (-200, 60)] {
            let said = said_over_midnight(LEAP_DAY_END, behind, |at| {
                let offset = if at < late { 37 } else { after };
                ((at < 0).then_some(by), offset)
            });
            let what = format!("{by} {behind} {late}: {said:?}");
            assert_eq!(said.len(), 3, "{what}");
            // It starts serving after listening.
            assert_eq!(said[0].1, (37, VALID), "{what}");
            assert_eq!(said[1], (-12 * 3_600, (37, VALID | flag)), "{what}");
            assert_eq!(said[2].1, (after, VALID), "{what}");
            // A host a good way ahead has the new offset first.
            let at = if behind < -60 { behind + 60 } else { 0 };
            assert!((at - 2..=at + 2).contains(&said[2].0), "{what}");
        }
    }

    // With an offset not known to be right, no leap second is known.
    let mut clock = OrdinaryClock::new(
        config(1, true, 100),
        ClockModel::fixed(0, LEAP_DAY_END * DAY_NS + (37 - 3_600) * S),
    );
    let leap = HostLeap {
        by: 1,
        in_ns: 3_600 * S,
    };
    clock.set_known_leap(Some(leap), 0);
    assert_eq!(clock.announce_flags(0), VALID | FLAG_LEAP61);
    clock.set_utc_offset_valid(false);
    assert_eq!(clock.announce_flags(0), FLAG_PTP_TIMESCALE);
}

/// 9.4: none is announced or made on a day no leap second is on (4 October
/// 2024), nor one the host takes back, an hour or 5 s before its midnight.
#[test]
fn a_leap_second_on_a_wrong_day_or_taken_back_is_not_made() {
    let wrong_day = said_over_midnight(20_000, 0, |at| ((at < 0).then_some(1), 37));
    assert_eq!(wrong_day.len(), 1, "{wrong_day:?}");
    // Taken back 5 s before the host's midnight, a clock 30 s ahead of the
    // host has made it already.
    for (before, clocks) in [(3_600, &[0, 30, -30][..]), (5, &[0, -30])] {
        for &behind in clocks {
            let said =
                said_over_midnight(LEAP_DAY_END, behind, |at| ((at < -before).then_some(1), 37));
            assert!(
                said.iter().all(|(_, (offset, _))| *offset == 37),
                "{said:?}"
            );
            assert_eq!(said.last().unwrap().1, (37, VALID), "{said:?}");
        }
    }
}

/// I.3.3: with 17.8 off, a better leader at another interval is said, once,
/// and a flood of them once a minute; with it on, or at the same interval,
/// nothing.
#[test]
fn a_leader_at_another_announce_interval_is_said_under_the_standard_election() {
    let said = |election, stated: i8, flood: bool| {
        let config = ClockConfig {
            election,
            ..strict(5, 200)
        };
        let mut clock = started(config, 1_000);
        for second in 0..120u8 {
            let last = if flood { second } else { 1 };
            let bytes = announce_at(last, 10, u16::from(second), stated);
            clock.handle_message(&bytes, i64::from(second) * S);
        }
        all_events(&clock)
            .iter()
            .filter(|e| {
                matches!(e, PtpEvent::AnnounceIntervalDiffers { stated_log, own_log: 1, .. }
                    if *stated_log == stated)
            })
            .count()
    };
    assert_eq!(said(Election::STANDARD, 3, false), 1);
    assert_eq!(said(Election::STANDARD, 3, true), 2);
    assert_eq!(said(Election::STANDARD, 1, false), 0);
    assert_eq!(said(Election::ANYWAY, 3, false), 0);
    assert_eq!(said(Election::STANDARD, 0x7f, false), 0, "a unicast one");
}

/// 9.4: a leader that announced a leap second on another day than 30 June
/// or 31 December is not believed on UTC: its offset is kept, for want of a
/// better, and not announced as valid when its time is carried on.
#[test]
fn a_lost_leaders_leap_second_on_a_wrong_day_makes_its_offset_not_valid() {
    let after = |day: i64, flags: u16| {
        // Noon of the day before `day`.
        let start_s = day * 86_400 - 43_200 + 37;
        let mut network = Network::new(vec![
            clock(1, true, 2, start_s),
            clock(2, true, 200, start_s + 7),
        ]);
        network.run(20.0);
        network.clocks[0].carried_utc = (flags != 0).then_some(CarriedUtc {
            offset: 37,
            leap: Some((i64::MAX, 1)),
            host_late_until: None,
            disputed: false,
            doubtful: false,
            said: false,
        });
        network.run(20.0);
        assert!(network.clocks[1].status().locked());
        network.running[0] = false;
        while network.role(1) != Role::Leader {
            network.run(1.0);
        }
        let clock = &network.clocks[1];
        (
            clock.own_announce().utc_offset,
            clock.announce_flags(network.now),
        )
    };
    let leap = FLAG_LEAP61;
    assert_eq!(after(20_000, 0), (37, VALID));
    assert_eq!(after(20_000, leap), (37, FLAG_PTP_TIMESCALE));
    assert_eq!(after(LEAP_DAY_END, leap), (37, VALID | leap));
}

/// 9.3.5: the time properties are the leader's while it is followed, though
/// each differs from this clock's own, and this clock's own after.
#[test]
fn the_time_properties_are_the_leaders_while_it_is_followed() {
    let mut clock = started(strict(5, 200), 1_000);
    let own = clock.data_sets(0).time_properties;
    let flags = FLAG_LEAP61 | FLAG_UTC_OFFSET_VALID | 0x0010 | 0x0020;
    for sequence in 0..2u16 {
        let (mut header, message) = ptp::parse(&foreign_announce(1, 10, sequence)).unwrap();
        let Message::Announce(mut announce) = message else {
            unreachable!()
        };
        header.flags = flags;
        announce.utc_offset = 41;
        announce.time_source = 0x20;
        let bytes = ptp::write(&header, &Message::Announce(announce)).unwrap();
        clock.handle_message(&bytes, i64::from(sequence) * S);
    }
    let theirs = clock.data_sets(S).time_properties;
    assert_eq!(theirs.utc_offset, 41);
    assert_eq!(theirs.time_source, 0x20);
    assert_eq!(u16::from(theirs.flags), flags);
    assert_ne!(theirs, own);
    let at = polled(&mut clock, S, 60 * S).expect("it serves");
    let again = clock.data_sets(at).time_properties;
    assert_eq!((again.time_source, again.utc_offset), (0xa0, 37));
    assert_eq!(again.flags & 0x30, 0, "never traceable");
}

/// 8.2.2.3: currentDS.offsetFromTimeTransmitter is the offset last measured.
#[test]
fn the_offset_from_the_leader_is_read_back() {
    let mut network = Network::new(vec![clock(1, true, 100, 1_000), clock(2, false, 128, 0)]);
    network.rx_noise = vec![(1, 40_000)];
    network.run(30.0);
    let mut seen = std::collections::HashSet::new();
    for _ in 0..20 {
        network.run(0.5);
        let follower = &network.clocks[1];
        let offset = follower.follower.last_offset_ns().expect("measured");
        assert!(offset.abs() < 200_000, "{offset}");
        let read = follower.data_sets(network.now).current.offset_from_master;
        assert_eq!(read, ptp::management::time_interval(offset));
        seen.insert(read);
    }
    assert!(seen.len() > 5, "it moves with the noise: {seen:?}");
}

/// 9.5.9.3: a two-step Sync carries an origin and a correction of 0.
#[test]
fn a_two_step_sync_carries_no_time_and_no_correction() {
    let mut network = Network::new(vec![clock(1, true, 100, 1_000)]);
    network.run(10.0);
    let mut syncs = 0;
    for bytes in &network.sent {
        if let Ok((header, Message::Sync { origin_ns })) = ptp::parse(bytes) {
            assert!(header.two_step());
            assert_eq!((origin_ns, header.correction), (0, 0));
            syncs += 1;
        }
    }
    assert!(syncs > 20, "{syncs}");
}

/// 9.5.2.2: every kind of message a clock sends, heard again by it, changes
/// nothing and is answered by nothing.
#[test]
fn a_clocks_own_messages_heard_again_are_ignored() {
    for mechanism in [DelayMechanism::E2E, DelayMechanism::P2P] {
        let run = |echo| {
            let clocks = [(1, 100), (2, 200)].map(|(last, priority1)| {
                let config = ClockConfig {
                    delay_mechanism: Some(mechanism),
                    ..config(last, true, priority1)
                };
                started(config, 1_000)
            });
            let mut network = Network::new(clocks.into());
            network.echo = echo;
            network.run(60.0);
            assert_eq!(network.role(0), Role::Leader);
            assert!(network.clocks[1].status().locked());
            let times = [network.time(0), network.time(1)];
            let sets = network.clocks[1].data_sets(network.now);
            (network.sent, times, format!("{sets:?}"))
        };
        let (alone, echoed) = (run(false), run(true));
        assert!(alone == echoed, "{mechanism:?}");
        let mut kinds: Vec<u8> = alone.0.iter().map(|m| m[0] & 0x0f).collect();
        kinds.sort_unstable();
        kinds.dedup();
        let of_all: &[u8] = match mechanism {
            DelayMechanism::P2P => &[0x0, 0x2, 0x3, 0x8, 0xa, 0xb],
            _ => &[0x0, 0x1, 0x8, 0x9, 0xb],
        };
        assert_eq!(kinds, of_all);
    }
}

/// I.3.4.2: a follower takes the rate of a leader 0.01 % fast or slow.
#[test]
fn a_follower_follows_a_leader_100_ppm_off() {
    for drift in [100e-6, -100e-6] {
        let own = ClockModel {
            drift,
            ..ClockModel::fixed(0, 1_000 * S)
        };
        let leader = OrdinaryClock::new(config(1, true, 100), own);
        let mut network = Network::new(vec![leader, clock(2, false, 128, 0)]);
        network.run(60.0);
        assert!(network.clocks[1].status().locked());
        for _ in 0..60 {
            network.run(1.0);
            let off = network.time(1) - network.time(0);
            assert!(off.abs() < 2_000, "{drift}: {off} ns");
        }
        let rate = network.clocks[1].clock().unwrap().drift;
        assert!((rate - drift).abs() < 1e-6, "{rate}");
    }
}

/// 9.2.5 and figure 33: the clocks the commands run (class 248, or 255 for one
/// that only follows) are never in PRE_TIME_TRANSMITTER or PASSIVE: one goes from
/// listening to serving with no time between (9.2.6.11: N is 0 for M1 and
/// M2), and to following from serving. The other states are read back.
#[test]
fn the_port_goes_through_the_states_an_ordinary_clock_of_class_248_has() {
    use ptp::management::port_state;
    let mut network = Network::new(vec![
        started(strict(1, 100), 1_000),
        started(strict(2, 200), 1_000),
    ]);
    network.running[0] = false;
    let mut states: Vec<u8> = Vec::new();
    for step in 0..6_000 {
        network.running[0] = (1_500..4_000).contains(&step);
        network.run(0.01);
        let state = network.clocks[1].data_sets(network.now).port.state;
        if states.last() != Some(&state) {
            states.push(state);
        }
    }
    assert_eq!(
        states,
        [
            port_state::LISTENING,
            port_state::MASTER,
            port_state::UNCALIBRATED,
            port_state::SLAVE,
            port_state::MASTER,
        ]
    );
    for config in [
        ClockConfig::by_quality(0, identity(1), true),
        ClockConfig::last_resort(0, identity(1), true),
        ClockConfig::preferred(0, identity(1), 1, 1),
        ClockConfig::follow_only(0, identity(1)),
    ] {
        assert!(started(config, 0).quality().clock_class >= 128);
    }
}

fn st2059_2(change: impl FnOnce(&mut ClockConfig)) -> OrdinaryClock {
    let mut config = ClockConfig::follow_only(127, identity(2));
    config.profile = PtpProfile::St2059_2;
    change(&mut config);
    started(config, 0)
}

/// ST 2059-2:2021 6.5.1 to 6.5.3: the defaults, as the data sets say them;
/// domain 127 is `PtpProfile::default_domain`'s.
#[test]
fn the_st_2059_2_defaults_are_the_profiles() {
    assert_eq!(PtpProfile::St2059_2.default_domain(), 127);
    let DataSets { default, port, .. } = st2059_2(|_| ()).data_sets(0);
    assert_eq!((default.priority1, default.priority2), (128, 128));
    assert!(default.slave_only);
    assert_eq!(default.number_ports, 1);
    assert_eq!(port.log_announce_interval, 0);
    assert_eq!(port.announce_receipt_timeout, 3);
    assert_eq!(port.log_sync_interval, -3);
    assert_eq!(port.log_min_delay_req_interval, -3);
    assert_eq!(port.log_min_pdelay_req_interval, -3);
    assert_eq!(port.delay_mechanism, 1);
    assert_eq!(port.version, 2);
}

/// 6.5.2: each can be set over its whole range, and not beyond it.
#[test]
fn the_st_2059_2_values_can_be_set_over_their_ranges() {
    for log in -3..=1 {
        let clock = st2059_2(|c| c.intervals.log_announce_interval = Some(log));
        assert_eq!(clock.data_sets(0).port.log_announce_interval, log);
    }
    for sync in ST2059_2_LOG_SYNC_INTERVAL {
        for more in 0..=5 {
            let clock = st2059_2(|c| {
                c.intervals.log_sync_interval = Some(sync);
                c.log_min_pdelay_req_interval = Some(sync + more);
                c.intervals.log_min_delay_req_interval = Some(sync + more);
            });
            let port = clock.data_sets(0).port;
            assert_eq!(port.log_sync_interval, sync);
            assert_eq!(port.log_min_pdelay_req_interval, sync + more);
            assert_eq!(port.log_min_delay_req_interval, sync + more);
        }
    }
    for priority in [0, 1, 255] {
        let clock = st2059_2(|c| (c.priority1, c.priority2) = (priority, 255 - priority));
        let default = clock.data_sets(0).default;
        assert_eq!(
            (default.priority1, default.priority2),
            (priority, 255 - priority)
        );
    }
    let refused = |announce, sync| {
        let intervals = PortIntervals {
            log_announce_interval: announce,
            log_sync_interval: sync,
            ..PortIntervals::default()
        };
        intervals.refusal(PtpProfile::St2059_2).is_some()
    };
    assert!(!refused(Some(-3), Some(-7)) && !refused(Some(1), Some(-1)));
    assert!(refused(Some(-4), None) && refused(Some(2), None));
    assert!(refused(None, Some(-8)) && refused(None, Some(0)));
}

/// 6.4 and 6.5.2: with peer delay under the profile, the follower locks, and
/// its Pdelay_Reqs go at the Sync interval unless set, up to 32 times slower.
#[test]
fn an_st_2059_2_follower_locks_by_peer_delay_at_the_sync_interval() {
    for (sync, pdelay, every) in [(None, None, 0.125), (Some(-7), None, 1.0 / 128.0)]
        .into_iter()
        .chain([(None, Some(2), 4.0), (Some(-7), Some(-2), 0.25)])
    {
        let mut leader = config(1, true, 100);
        leader.domain = 127;
        leader.delay_mechanism = Some(DelayMechanism::P2P);
        let follower = st2059_2(|c| {
            c.delay_mechanism = Some(DelayMechanism::P2P);
            c.intervals.log_sync_interval = sync;
            c.log_min_pdelay_req_interval = pdelay;
        });
        let mut network = Network::new(vec![started(leader, 1_000), follower]);
        network.run(80.0);
        assert!(network.clocks[1].status().locked(), "{sync:?} {pdelay:?}");
        let off = network.time(1) - network.time(0);
        assert!(off.abs() < 2_000, "{off}");
        let status = network.clocks[1].status().peer_delay;
        let expected = 80.0 / every;
        let sent = status.requests_sent as f64;
        assert!((sent / expected - 1.0).abs() < 0.1, "{sent} of {expected}");
        assert_eq!(status.requests_refused, 0);
        if pdelay.is_none() {
            // Measured also where 16 answers do not span a second.
            assert!(status.neighbor_rate_ratio.is_some());
        }
    }
}

fn announces_or_syncs(sent: &[Transmit]) -> bool {
    sent.iter().any(|t| {
        matches!(
            ptp::parse(&t.bytes).unwrap().1,
            ptp::Message::Announce { .. } | ptp::Message::Sync { .. }
        )
    })
}

/// A clock alone that has served for 5 s, its link back just now.
fn came_back() -> (OrdinaryClock, i64) {
    let mut clock = started(config(5, true, 100), 1_000);
    let leads = polled(&mut clock, 0, 20 * S).expect("alone, it serves");
    let back = leads + 5 * S;
    assert!(polled(&mut clock, leads, back).is_some());
    clock.link_came_back(back);
    (clock, back)
}

/// 9.2: a port whose link was gone listens before it sends again, as another
/// clock may lead the network it comes back to; this computer keeps its time.
#[test]
fn a_lone_leader_whose_link_came_back_is_silent_and_its_time_is_given_throughout() {
    let (mut clock, back) = came_back();
    let (generation, time) = (clock.status().generation, clock.clock().unwrap());
    let mut first_sent = None;
    for step in 0..1_500i64 {
        let now = back + step * 10_000_000;
        let sent = clock.poll(now);
        assert_eq!(clock.clock(), Some(time), "at {step}");
        assert!(clock.status().locked());
        if announces_or_syncs(&sent) {
            first_sent.get_or_insert(now);
        }
        if first_sent.is_none() {
            assert!(clock.status().listening_after_link, "at {step}");
            assert!(sent.is_empty(), "at {step}");
            let asked = clock.handle_message(&delay_req(7, step as u16), now);
            assert!(asked.is_empty(), "a Delay_Req is answered at {step}");
        }
    }
    let silent = first_sent.expect("still alone, it sends again") - back;
    assert!(silent >= 2 * S, "after {silent} ns");
    let status = clock.status();
    assert!(!status.listening_after_link);
    assert_eq!((status.role, status.generation), (Role::Leader, generation));
}

/// Two quiet seconds, then another clock's Announces, once a second.
fn hears(clock: &mut OrdinaryClock, back: i64, priority1: u8) -> Vec<Transmit> {
    let mut sent = Vec::new();
    for step in 0..500i64 {
        let now = back + step * 10_000_000;
        if step >= 200 && step % 100 == 0 {
            let sequence = (step / 100) as u16;
            clock.handle_message(&foreign_announce(1, priority1, sequence), now);
        }
        sent.extend(clock.poll(now));
    }
    sent
}

/// The better clock heard while it listens is followed, and nothing of this
/// one's was sent to its network. So is a worse one that already serves
/// there (to take the role back from it without a step).
#[test]
fn a_clock_whose_link_came_back_follows_the_leader_it_hears_unheard() {
    for priority1 in [10, 200] {
        let (mut clock, back) = came_back();
        let sent = hears(&mut clock, back, priority1);
        assert!(!announces_or_syncs(&sent), "priority1 {priority1}");
        let status = clock.status();
        assert_eq!(status.role, Role::Follower, "priority1 {priority1}");
        assert!(!status.listening_after_link);
    }
}

/// A link that comes back every 2 s keeps this clock silent on it, and never
/// takes the time from this computer.
#[test]
fn a_link_that_flaps_does_not_take_the_time_away() {
    let (mut clock, back) = came_back();
    let time = clock.clock().unwrap();
    for step in 0..3_000i64 {
        let now = back + step * 10_000_000;
        if step % 200 == 0 {
            clock.link_came_back(now);
        }
        assert!(clock.poll(now).is_empty(), "at {step}");
        assert_eq!(clock.clock(), Some(time), "at {step}");
    }
}

/// The local clock stood still in a sleep: no time until it has listened,
/// whatever the link did just before.
#[test]
fn a_sleep_after_a_link_came_back_is_a_sleep() {
    let (mut clock, back) = came_back();
    clock.resumed(back + S, 30 * S);
    let status = clock.status();
    assert_eq!(status.role, Role::Listening);
    assert!(!status.listening_after_link && clock.clock().is_none());
}

/// A clock that follows keeps its leader: there is nothing it could say to
/// the network it comes back to.
#[test]
fn a_follower_whose_link_came_back_keeps_its_leader() {
    let mut clock = started(config(5, false, 0), 0);
    for sequence in 0..4u16 {
        clock.handle_message(&foreign_announce(1, 10, sequence), i64::from(sequence) * S);
    }
    assert_eq!(clock.status().role, Role::Follower);
    clock.link_came_back(4 * S);
    assert_eq!(clock.status().role, Role::Follower);
    assert!(!clock.status().listening_after_link);
}
