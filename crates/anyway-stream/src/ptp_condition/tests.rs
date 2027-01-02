// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The judge by itself: one set of facts for each reason, and what must hold
//! whatever the facts are. The same faults on real sockets:
//! `tests/ptp_condition.rs`.

use std::collections::BTreeSet;

use super::beside::tests::{announce, port, sync};
use super::beside::HeardBeside;
use super::*;
use crate::clock::ClockModel;
use crate::follower::{GrandmasterQuality, PathDelayChange};
use crate::ordinary_clock::{ClockConfig, OrdinaryClock, RefusedGrandmaster, REFUSED_KEPT};
use crate::ptp_unicast::{UnicastAddress, UnicastLeader, MAX_LEADERS};

const DOMAIN: u8 = 110;
/// 2026, on the PTP time scale.
const NOW_PTP: i64 = 1_798_000_000 * S;

/// A follower locked to clock 1, all well, at 100 s; the computer's clock is
/// right.
fn locked() -> Facts {
    let mut identity = port(99);
    identity.clock.0[0] = 2;
    let clock = OrdinaryClock::new(
        ClockConfig::follow_only(DOMAIN, identity),
        ClockModel::fixed(0, 0),
    );
    let mut status = clock.status();
    status.role = Role::Follower;
    status.not_serving = None;
    status.follower.state = LockState::Locked;
    status.follower.leader = Some(port(1));
    status.follower.grandmaster = Some(port(1).clock);
    status.follower.path_delay_ns = Some(48_000);
    status.follower.last_path_delay_ns = Some(48_000);
    status.follower.jitter_ns = 900.0;
    status.follower.sync_count = 100;
    status.leader_syncs = 100;
    status.leader_announces = 20;
    status.leader_sync_log_interval = Some(-3);
    status.grandmaster_quality = Some(GrandmasterQuality {
        time_traceable: true,
        frequency_traceable: true,
        ptp_timescale: true,
        utc_offset_valid: true,
        utc_offset: 37,
        clock_class: 6,
        clock_accuracy: 0x21,
        time_source: 0x20,
    });
    Facts {
        now_ns: 100 * S,
        started_ns: 0,
        interface: "eth0 (192.0.2.10)".into(),
        domain: DOMAIN,
        status,
        unicast: None,
        away: false,
        link_up: Some(true),
        unsent: [0; 2],
        asked_to_lead: false,
        lock: Lock::Locked,
        off_ns: None,
        seen_off_ns: None,
        slewing: false,
        delay_age_ns: Some(S / 2),
        long_way_ns: None,
        stamps: Timestamping::Hardware,
        card_fell_back: false,
        card_fails: false,
        unstamped: None,
        card_not_permitted: false,
        card: None,
        around: Around::default(),
        peers_heard: PeersHeard::None,
        ethernet: EthernetHeard::default(),
        ethernet_look: EthernetLook::NotLooked,
        leaders_time_ns: Some(NOW_PTP),
        difference: Some((1_000, Compared::Now)),
        utc_offset_here: Some(37),
        sys: None,
    }
}

/// The same, still measuring.
fn locking() -> Facts {
    let mut facts = locked();
    facts.lock = Lock::None;
    facts.status.follower.state = LockState::Locking;
    facts.status.follower.path_delay_ns = None;
    facts.status.follower.last_path_delay_ns = None;
    facts.delay_age_ns = None;
    facts
}

/// Nobody followed, for a long time.
fn alone() -> Facts {
    let mut facts = locking();
    facts.status.role = Role::Listening;
    facts.status.follower.state = LockState::NoLeader;
    facts.status.follower.leader = None;
    facts.status.follower.grandmaster = None;
    facts.status.grandmaster_quality = None;
    facts.leaders_time_ns = None;
    facts.difference = None;
    facts.ethernet_look = EthernetLook::Looked;
    facts
}

fn leading() -> Facts {
    let mut facts = alone();
    facts.status.role = Role::Leader;
    facts
}

/// `ptp sys` that steers and is in step.
fn steering() -> Facts {
    let mut facts = locked();
    facts.sys = Some(SysFacts {
        steers: true,
        alongside: false,
        state: SysState::Locked,
        no_reading: None,
        kernel: Some(KernelSync::Synchronised {
            est_error_us: 1,
            max_error_us: 100,
            tai_offset: Some(37),
        }),
        utc_offset: UtcOffset::given(37),
        offset_ns: Some(200),
        at_start: Some(AtStart {
            grandmaster: port(1).clock,
            by_ns: 1_000,
            kept: true,
        }),
    });
    facts
}

/// Looks four times a second for `seconds` while all goes on as it is:
/// Syncs and Announces come, delays are measured. `each` changes the facts.
fn run(
    facts: &Facts,
    memory: &mut Memory,
    seconds: i64,
    mut each: impl FnMut(&mut Facts, u64),
) -> Condition {
    let mut last = None;
    for look in 0..=(4 * seconds) as u64 {
        let mut now = facts.clone();
        now.now_ns += look as i64 * S / 4;
        let status = &mut now.status;
        if status.role == Role::Follower {
            status.leader_syncs += 2 * look;
            status.follower.sync_count += 2 * look;
            status.leader_announces += look / 4;
        }
        each(&mut now, look);
        last = Some(judge(&now, memory));
    }
    last.unwrap()
}

fn after(facts: &Facts, seconds: i64) -> Condition {
    run(facts, &mut Memory::default(), seconds, |_, _| {})
}

fn codes(condition: &Condition, purpose: Purpose, level: Level) -> Vec<&'static str> {
    let of = condition.reasons.iter();
    of.filter(|s| s.level(purpose) == level && !s.reason.only_on_request())
        .map(|s| s.reason.code())
        .collect()
}

fn stops(condition: &Condition) -> Vec<&'static str> {
    codes(condition, Purpose::Audio, Level::Stops)
}

fn notes(condition: &Condition) -> Vec<&'static str> {
    codes(condition, Purpose::Audio, Level::Note)
}

#[test]
fn a_good_clock_is_ready_after_two_seconds_and_has_nothing_to_say() {
    let mut memory = Memory::default();
    let first = judge(&locked(), &mut memory);
    assert_eq!((first.state, first.audio), (State::Locked, Ready::No));
    assert_eq!(stops(&first), ["gathering"]);
    let good = after(&locked(), 6);
    assert_eq!((good.state, good.audio), (State::Locked, Ready::Yes));
    assert_eq!(good.time_of_day, Ready::NotSetHere);
    assert_eq!(good.reasons, []);
    // Not a moment earlier than 8 Syncs and 2 s after the lock.
    let mut ready_at = None;
    run(&locked(), &mut Memory::default(), 6, |_, _| {});
    let mut memory = Memory::default();
    for look in 0..24 {
        let mut facts = locked();
        facts.now_ns += look * S / 4;
        facts.status.follower.sync_count += look as u64;
        facts.status.leader_syncs += look as u64;
        if judge(&facts, &mut memory).audio == Ready::Yes {
            ready_at.get_or_insert(look);
        }
    }
    assert_eq!(ready_at, Some(8 + 8));
}

/// The facts for each reason, after how long, and whether it stops audio.
fn cases() -> Vec<(&'static str, Condition)> {
    let mut cases = Vec::new();
    let mut case = |code, condition| cases.push((code, condition));
    let with = |mut facts: Facts, change: &dyn Fn(&mut Facts)| {
        change(&mut facts);
        facts
    };
    case(
        "interface_away",
        after(&with(alone(), &|f| f.away = true), 1),
    );
    case(
        "no_link",
        after(&with(leading(), &|f| f.link_up = Some(false)), 3),
    );
    let unsent = |facts: Facts, unsent| after(&with(facts, &|f| f.unsent = unsent), 3);
    case("cannot_send", unsent(leading(), [UNSENT, 0]));
    case("cannot_send", unsent(leading(), [0, UNSENT]));
    case("cannot_send", unsent(locking(), [UNSENT, 0]));
    case(
        "stamps_gone",
        after(&with(locking(), &|f| f.card_fails = true), 1),
    );
    case(
        "syncs_unstamped",
        after(
            &with(locking(), &|f| {
                (f.card_fails, f.unstamped) = (true, f.status.follower.leader);
            }),
            1,
        ),
    );
    case(
        "own_identity_used",
        after(
            &with(alone(), &|f| {
                f.status.not_serving = Some(NotServing::IdentityClash);
            }),
            1,
        ),
    );
    let refused = |f: &mut Facts| {
        let mut all = [None; REFUSED_KEPT];
        all[0] = Some(RefusedGrandmaster {
            grandmaster: port(5).clock,
            sender: port(5),
            announce: super::beside::tests::saying(5),
            last_heard_ns: f.now_ns,
        });
        f.status.refused_grandmasters = all;
    };
    case("not_allowed", after(&with(alone(), &refused), 1));
    let heard = |facts: &Facts, seconds, tell: fn(&HeardBeside, i64)| {
        let beside = HeardBeside::default();
        run(facts, &mut Memory::default(), seconds, |now, _| {
            tell(&beside, now.now_ns);
            now.around = beside.around();
        })
    };
    let only_syncs = |b: &HeardBeside, at| sync(b, 1, DOMAIN, at);
    case("sync_no_announce", heard(&alone(), 8, only_syncs));
    let only_announces = |b: &HeardBeside, at| announce(b, 1, DOMAIN, at);
    case("announce_no_sync", heard(&alone(), 8, only_announces));
    let far = |b: &HeardBeside, at| {
        let mut saying = super::beside::tests::saying(1);
        saying.steps_removed = 255;
        super::beside::tests::announce_as(b, 1, DOMAIN, at, saying);
        sync(b, 1, DOMAIN, at);
    };
    case("heard_not_followed", heard(&alone(), 20, far));
    let half = |b: &HeardBeside, at| {
        announce(b, 1, DOMAIN, at);
        super::beside::tests::two_step_sync(b, 1, DOMAIN, at);
    };
    case("sync_no_follow_up", heard(&alone(), 10, half));
    case("sync_no_follow_up", heard(&locking(), 10, half));
    let elsewhere = |b: &HeardBeside, at| {
        announce(b, 1, DOMAIN + 1, at);
        sync(b, 1, DOMAIN + 1, at);
    };
    case("other_domain", heard(&alone(), 3, elsewhere));
    case("other_domain", heard(&leading(), 3, elsewhere));
    let version_1 = |b: &HeardBeside, at| b.hear_version_1(at);
    case("only_version_1", heard(&leading(), 3, version_1));
    case(
        "only_ethernet",
        after(&with(alone(), &|f| f.ethernet.ptp_ns = Some(f.now_ns)), 3),
    );
    case(
        "only_gptp",
        after(&with(alone(), &|f| f.ethernet.gptp_ns = Some(f.now_ns)), 3),
    );
    case("no_leader", after(&alone(), 1));
    case(
        "may_not_lead",
        after(
            &with(alone(), &|f| {
                f.asked_to_lead = true;
                f.status.not_serving = Some(NotServing::Wireless);
            }),
            1,
        ),
    );
    let mut fresh = alone();
    fresh.started_ns = fresh.now_ns;
    case("still_listening", after(&fresh, 3));
    case("gathering", after(&locking(), 1));

    let unanswered = |facts: &Facts, seconds, change: &dyn Fn(&mut Facts)| {
        run(facts, &mut Memory::default(), seconds, |now, look| {
            now.status.delay_resps_missing = look / 4;
            now.delay_age_ns = facts.delay_age_ns.map(|age| age + look as i64 * S / 4);
            change(now);
        })
    };
    case("delay_unanswered", unanswered(&locking(), 5, &|_| {}));
    case(
        "delay_way_differs_we_e2e",
        unanswered(&locking(), 5, &|f| f.peers_heard = PeersHeard::Leader),
    );
    case(
        "delay_way_may_differ",
        unanswered(&locking(), 5, &|f| f.peers_heard = PeersHeard::Neighbour),
    );
    case("not_known_why", after(&locking(), 20));
    case("delay_old", unanswered(&locked(), 5, &|_| {}));
    case("delay_old", unanswered(&locked(), 140, &|_| {}));
    let peer = |change: fn(&mut ClockStatus, u64)| {
        run(&locking(), &mut Memory::default(), 5, |now, look| {
            now.status.peer_delay.mechanism = DelayMechanism::P2P;
            now.status.peer_delay.responses_missing = look / 4;
            change(&mut now.status, look);
        })
    };
    case("peer_unanswered", peer(|_, _| {}));
    case(
        "delay_way_differs_we_p2p",
        peer(|status, look| status.peer_delay.other_mechanism = look),
    );
    case(
        "way_too_long",
        run(&locking(), &mut Memory::default(), 5, |now, look| {
            now.status.delay_resps_refused = look / 4;
            now.long_way_ns = Some(12_300_000);
        }),
    );
    case(
        "leader_copied",
        run(&locked(), &mut Memory::default(), 5, |now, look| {
            now.status.leader_contested = u64::from(look > 2);
        }),
    );
    case(
        "announce_no_sync",
        run(&locked(), &mut Memory::default(), 5, |now, look| {
            (now.status.leader_syncs, now.status.follower.sync_count) = (100, 100);
            if look > 12 {
                now.lock = Lock::None;
                now.status.no_sync = 1;
            }
        }),
    );
    case(
        "leader_silent",
        run(&locked(), &mut Memory::default(), 5, |now, _| {
            (now.status.leader_syncs, now.status.leader_announces) = (100, 20);
        }),
    );
    case(
        "step_held",
        after(&with(locked(), &|f| f.status.step_held = Some(5 * S)), 3),
    );
    case(
        "leader_moves",
        after(&with(locked(), &|f| f.lock = Lock::Unsure), 3),
    );
    case(
        "path_delay_changed",
        after(&with(locked(), &path_delay_changed), 3),
    );
    case(
        "path_delay_changed",
        after(&with(steering(), &path_delay_changed), 3),
    );
    case(
        "noisy",
        after(&with(locked(), &|f| f.status.follower.jitter_ns = 4.2e6), 3),
    );
    case(
        "adjusting",
        after(&with(locked(), &|f| f.slewing = true), 3),
    );
    let two = |b: &HeardBeside, at| {
        announce(b, 1, DOMAIN, at);
        announce(b, 2, DOMAIN, at);
    };
    case("two_leaders", heard(&locked(), 12, two));
    case(
        "two_leaders",
        heard(&leading(), 12, |b, at| {
            announce(b, 2, DOMAIN, at);
            sync(b, 2, DOMAIN, at);
        }),
    );
    case("leads_alone", after(&leading(), 3));
    case(
        "ethernet_not_looked",
        after(
            &with(leading(), &|f| f.ethernet_look = EthernetLook::NotPermitted),
            3,
        ),
    );
    case(
        "another_program",
        after(&with(locked(), &|f| f.status.another_program = true), 3),
    );
    case(
        "stamps_soft",
        after(&with(locked(), &|f| f.card_fell_back = true), 3),
    );
    let off = |by_ns: i64| {
        after(
            &with(locked(), &|f| f.difference = Some((by_ns, Compared::Now))),
            3,
        )
    };
    case("leader_37", off(-37 * S + 20_000_000));
    case("leader_36", off(-36 * S - 20_000_000));
    case("leader_off", off(5 * S));
    case(
        "leader_1970",
        after(&with(locked(), &|f| f.leaders_time_ns = Some(900 * S)), 3),
    );
    case(
        "time_not_compared",
        after(&with(locked(), &|f| f.difference = None), 3),
    );
    let quality = |facts: Facts, change: fn(&mut GrandmasterQuality)| {
        let mut facts = facts;
        change(facts.status.grandmaster_quality.as_mut().unwrap());
        after(&facts, 3)
    };
    case("utc_offset_wrong", quality(locked(), |q| q.utc_offset = 36));
    case(
        "time_not_vouched",
        quality(steering(), |q| q.time_traceable = false),
    );
    case(
        "time_scale_own",
        quality(steering(), |q| q.ptp_timescale = false),
    );
    case(
        "accuracy_not_said",
        quality(steering(), |q| q.clock_accuracy = 0xfe),
    );
    let sys = |change: fn(&mut SysFacts)| {
        let mut facts = steering();
        change(facts.sys.as_mut().unwrap());
        after(&facts, 3)
    };
    case("shared_clock", sys(|s| s.alongside = true));
    case(
        "utc_offset_not_known",
        sys(|s| s.utc_offset = UtcOffset::built_in()),
    );
    case(
        "step_refused",
        sys(|s| {
            s.no_reading = Some(NoReading::StepRefused);
            s.kernel = Some(KernelSync::Unsynchronised);
            s.offset_ns = Some(-5 * S);
        }),
    );
    case(
        "time_settling",
        sys(|s| s.kernel = Some(KernelSync::Unsynchronised)),
    );
    let mut unset = steering();
    unset.sys.as_mut().unwrap().kernel = Some(KernelSync::Unsynchronised);
    case("time_not_settled", after(&unset, 310));
    case("date_not_checked", after(&not_kept(5 * S), 5));
    case("date_not_checked", after(&not_kept(-37 * S), 5));
    // The way changed by 8 ms, and it was not measured since.
    case(
        "way_not_measured_since",
        run(&locked(), &mut Memory::default(), 12, |now, look| {
            now.delay_age_ns = Some(look as i64 * S / 4);
            now.status.generation = u64::from(look > 8);
        }),
    );

    let asked = |change: UnicastState| {
        let mut facts = alone();
        let mut leaders = [None; MAX_LEADERS];
        leaders[0] = Some(UnicastLeader {
            address: UnicastAddress::new([192, 0, 2, 7].into()).unwrap(),
            identity: Some(port(1)),
            state: change,
            elsewhere: None,
        });
        facts.unicast = Some(UnicastStatus {
            leaders,
            ..UnicastStatus::default()
        });
        after(&facts, 3)
    };
    case(
        "asked_no_answer",
        asked(UnicastState::NoAnswer { for_s: 9 }),
    );
    case("asked_refused", asked(UnicastState::Refuses));
    case("asked_withdrawn", asked(UnicastState::Withdrew));
    case("asked_wrong_rate", asked(UnicastState::WrongInterval(3)));
    case("way_too_long", asked(UnicastState::TooFar));
    let silent = |service| asked(UnicastState::Silent(service));
    case("sync_no_announce", silent(Service::Announce));
    case("announce_no_sync", silent(Service::Sync));
    case("delay_unanswered", silent(Service::DelayResp));

    let set_by = |change: &dyn Fn(&mut CardClock)| {
        let mut card = card_held();
        card.held = false;
        change(&mut card);
        with(locked(), &|f| f.card = Some(card))
    };
    let here = set_by(&|card| card.leader_here = true);
    case("leader_here", after(&here, 3));
    let settling = set_by(&|_| {});
    case("card_settling", after(&settling, 3));
    case("card_apart", after(&settling, 20));
    case(
        "card_apart",
        after(&set_by(&|card| card.offset_ns = None), 20),
    );
    let refuses = run(&settling, &mut Memory::default(), 3, |f, look| {
        f.card.as_mut().unwrap().refusals = look;
    });
    case("card_refuses", refuses);
    cases
}

#[test]
fn each_fault_gives_its_reason_and_no_other_that_stops() {
    let mut reached = BTreeSet::new();
    for (code, condition) in cases() {
        reached.insert(code);
        let all: Vec<_> = condition.reasons.iter().map(|s| s.reason.code()).collect();
        assert!(all.contains(&code), "{code}: {all:?}");
        let purpose = match condition.time_of_day {
            Ready::NotSetHere => Purpose::Audio,
            _ => Purpose::TimeOfDay,
        };
        let stopping = codes(&condition, purpose, Level::Stops);
        if stopping.contains(&code) {
            assert_eq!(stopping, [code]);
            assert_ne!(condition.ready(purpose), Ready::Yes, "{code}");
        } else {
            assert!(stopping.is_empty(), "{code}: {stopping:?}");
            assert_eq!(condition.ready(purpose), Ready::Yes, "{code}");
        }
        if !condition.reasons[0].reason.only_on_request() && code != "ethernet_not_looked" {
            let main = condition.main_reason(purpose).unwrap();
            assert_eq!(main.reason.code(), code);
        }
    }
    let every: BTreeSet<_> = Reason::one_of_each().iter().map(Reason::code).collect();
    assert_eq!(reached, every, "a reason without a case");
}

/// The card's clock, set by this program and on the leader's time.
fn card_held() -> CardClock {
    CardClock {
        phc_index: 0,
        held: true,
        leader_here: false,
        offset_ns: Some(-35),
        disagree: false,
        steps: 1,
        last_step_ns: Some(4 * S),
        refusals: 0,
    }
}

/// Whoever had the card's clock set reads it: ready is when it is right too.
#[test]
fn a_card_clock_that_is_set_has_to_be_held_before_the_clock_is_ready() {
    let mut facts = locked();
    facts.card = Some(card_held());
    let mut memory = Memory::default();
    let good = run(&facts, &mut memory, 3, |_, _| {});
    assert_eq!(good.audio, Ready::Yes);
    assert_eq!(good.card, facts.card);
    facts.now_ns += 3 * S;
    facts.card.as_mut().unwrap().held = false;
    let lost = run(&facts, &mut memory, 1, |_, _| {});
    assert_eq!((lost.state, lost.audio), (State::Locked, Ready::No));
    assert_eq!(stops(&lost), ["card_settling"]);
    // Without a leader that is the reason, and not what follows from it.
    let mut alone = alone();
    alone.card = facts.card;
    assert_eq!(stops(&after(&alone, 9)), ["no_leader"]);
}

/// Time messages come and are not let to the card's clock: that they come is
/// not denied.
#[test]
fn a_card_clock_that_no_message_may_set_is_not_said_to_hear_none() {
    let mut facts = locked();
    let mut card = card_held();
    (card.held, card.offset_ns, card.disagree) = (false, None, true);
    facts.card = Some(card);
    let apart = after(&facts, 20);
    assert_eq!(stops(&apart), ["card_apart"]);
    let said = apart.reasons[0].reason.sentence();
    assert!(said.contains("do not agree"), "{said}");
    card.disagree = false;
    facts.card = Some(card);
    let said = after(&facts, 20).reasons[0].reason.sentence();
    assert!(said.contains("no time message came"), "{said}");
}

/// Found on a Raspberry Pi 5 on 2026-12-28: a card that passes over PTP 2.1
/// was taken for a firewall.
#[test]
fn syncs_that_arrive_without_the_cards_stamp_are_not_said_to_stay_away() {
    let mut facts = locking();
    let leader = facts.status.follower.leader;
    let quiet = |facts: &Facts| {
        run(facts, &mut Memory::default(), 5, |now, _| {
            (now.status.leader_syncs, now.status.follower.sync_count) = (0, 0);
        })
    };
    assert_eq!(stops(&quiet(&facts)), ["announce_no_sync"]);
    for (fails, not_permitted) in [(false, false), (true, false), (true, true)] {
        facts.unstamped = leader;
        (facts.card_fails, facts.card_not_permitted) = (fails, not_permitted);
        let condition = quiet(&facts);
        assert_eq!(stops(&condition), ["syncs_unstamped"]);
        let reason = &condition.reasons[0].reason;
        assert!(reason.sentence().contains("arrive"), "{reason:?}");
        let next = reason.next_step();
        assert!(!next.contains("firewall"), "{next}");
        assert_eq!(next.contains("the right"), not_permitted, "{next}");
    }
    // Another clock's, and the leader's do stay away.
    facts.card_fails = false;
    facts.unstamped = Some(port(9));
    assert_eq!(stops(&quiet(&facts)), ["announce_no_sync"]);
}

/// An unsure time says how far off it may be, and audio goes on by it: ready
/// up to 1 ms, and not beyond, or when that is not known. The time of day is
/// not ready.
#[test]
fn an_unsure_clock_is_ready_for_audio_as_long_as_the_sound_does_not_mind() {
    let mut facts = steering();
    facts.lock = Lock::Unsure;
    for (off_ns, ready) in [
        (Some(312_000), Ready::Yes),
        (Some(1_000_000), Ready::Yes),
        (Some(1_000_001), Ready::No),
        (Some(8_000_000), Ready::No),
        (None, Ready::No),
    ] {
        facts.off_ns = off_ns;
        let condition = after(&facts, 4);
        assert_eq!(
            (condition.state, condition.audio),
            (State::Unsure, ready),
            "{off_ns:?}"
        );
        assert_eq!(condition.time_of_day, Ready::No);
        assert_eq!(condition.time_error_ns, off_ns);
        let said = match ready {
            Ready::Yes => notes(&condition),
            _ => stops(&condition),
        };
        assert_eq!(said, ["leader_moves"]);
    }
    // Nobody says how long the way takes any more: that is said, with its own
    // bound, and not that the leader moves. Unless the Syncs show that.
    facts.off_ns = Some(1_700_000);
    for (age_s, seen_ns, ready, why) in [
        (100, 60_000, Ready::Yes, vec!["delay_old"]),
        (130, 60_000, Ready::No, vec!["delay_old"]),
        (100, 1_200_000, Ready::No, vec!["leader_moves"]),
    ] {
        facts.delay_age_ns = Some(age_s * S);
        facts.seen_off_ns = Some(seen_ns);
        let condition = after(&facts, 4);
        assert_eq!(condition.audio, ready, "{age_s} s");
        assert_eq!(condition.time_of_day, Ready::No);
        let said = match ready {
            Ready::Yes => notes(&condition),
            _ => stops(&condition),
        };
        assert_eq!(said, why, "{age_s} s");
    }
    facts.delay_age_ns = Some(S / 2);
    // It becomes unsure and sure again while it runs: ready throughout.
    let mut memory = Memory::default();
    for look in 0..80 {
        facts.now_ns += S / 4;
        facts.status.follower.sync_count += 2;
        facts.status.leader_syncs += 2;
        facts.status.leader_announces += look % 2;
        facts.lock = [Lock::Locked, Lock::Unsure][usize::from(look % 9 >= 5)];
        facts.off_ns = Some(200_000);
        let audio = judge(&facts, &mut memory).audio;
        assert!(audio == Ready::Yes || look < 20, "{look}");
    }
}

/// 19 ms more one way, two minutes ago.
fn path_delay_changed(facts: &mut Facts) {
    facts.status.follower.path_delay_change = Some(PathDelayChange {
        before_ns: 21_000,
        now_ns: 9_521_000,
        changed_at_ns: facts.now_ns - 127 * S,
    });
}

/// It is told beside "ready" and changes nothing of it, nor of the state,
/// however large it is; and its age goes by when the path delay changed.
#[test]
fn a_path_delay_that_changed_for_good_is_a_note_beside_ready() {
    for facts in [locked(), steering()] {
        let good = after(&facts, 6);
        let mut changed = facts;
        path_delay_changed(&mut changed);
        let told = after(&changed, 6);
        assert_eq!((told.state, told.audio), (State::Locked, Ready::Yes));
        assert_eq!(
            (good.state, good.audio, good.time_of_day),
            (told.state, told.audio, told.time_of_day)
        );
        assert_eq!(good.audio_since_ns, told.audio_since_ns);
        let [Standing {
            reason: Reason::PathDelayChanged {
                seconds, error_ns, ..
            },
            audio: Level::Note,
            time_of_day: Level::Note,
            ..
        }] = &told.reasons[..]
        else {
            panic!("{:?}", told.reasons);
        };
        assert_eq!((*seconds, *error_ns), (133, 9_500_000));
    }
}

#[test]
fn an_old_delay_is_a_note_until_it_is_too_old() {
    let old: Vec<Ready> = cases()
        .into_iter()
        .filter(|(code, _)| *code == "delay_old")
        .map(|(_, condition)| {
            assert_eq!(condition.state, State::Locked);
            condition.audio
        })
        .collect();
    assert_eq!(old, [Ready::Yes, Ready::No]);
}

/// `ptp sys` on a computer that did not know the time, with a leader that was
/// `by_ns` away from it.
fn not_kept(by_ns: i64) -> Facts {
    let mut facts = steering();
    facts.difference = None;
    facts.sys.as_mut().unwrap().at_start = Some(AtStart {
        grandmaster: port(1).clock,
        by_ns,
        kept: false,
    });
    facts
}

#[test]
fn a_date_that_was_not_checked_is_said() {
    let condition = after(&not_kept(5 * S), 5);
    assert_eq!(condition.time_of_day, Ready::Yes);
    assert_eq!(
        codes(&condition, Purpose::TimeOfDay, Level::Note),
        ["date_not_checked"]
    );
    // Just as far behind as a leader that sends UTC: no plain yes.
    let condition = after(&not_kept(-37 * S), 5);
    assert_eq!(condition.time_of_day, Ready::No);
    assert_eq!(condition.audio, Ready::Yes);
}

/// What was measured of one leader is not said of the next.
#[test]
fn the_leader_before_is_not_compared_for_this_one() {
    let mut facts = steering();
    let sys = facts.sys.as_mut().unwrap();
    sys.at_start.as_mut().unwrap().by_ns = -37 * S;
    let of = |facts: &Facts| difference(facts, facts.sys.as_ref());
    assert_eq!(of(&facts), Some((-37 * S, Compared::AtStart)));
    facts.status.follower.grandmaster = Some(port(2).clock);
    assert_eq!(of(&facts), None);
}

/// Requests that never leave are not counted as unanswered: the age of the
/// measurement decides, whatever was counted.
#[test]
fn an_old_delay_stops_though_nothing_was_counted_as_missing() {
    let at_age = |unsent: u32, seconds: i64| {
        run(&locked(), &mut Memory::default(), seconds, |now, look| {
            now.delay_age_ns = Some(look as i64 * S / 4);
            now.unsent = [unsent, 0];
        })
    };
    let old = at_age(0, 60);
    assert_eq!((old.audio, notes(&old)), (Ready::Yes, vec![]));
    let old = at_age(0, 100);
    assert_eq!((old.audio, notes(&old)), (Ready::Yes, vec!["delay_old"]));
    let old = at_age(0, 130);
    assert_eq!((old.audio, stops(&old)), (Ready::No, vec!["delay_old"]));
    let old = at_age(9, 20);
    assert_eq!(old.audio, Ready::Yes);
    assert_eq!(notes(&old), ["cannot_send", "delay_old"]);
    let old = at_age(9, 130);
    assert_eq!(old.audio, Ready::No);
    assert_eq!(stops(&old), ["cannot_send", "delay_old"]);
}

/// After a change of the time or of the way the clock is ready again only
/// with a measurement of the way that is newer.
#[test]
fn a_way_measured_before_it_changed_is_not_ready() {
    let mut unready = 0;
    let measured_at = 48;
    let last = run(&locked(), &mut Memory::default(), 20, |now, look| {
        let since = if look < measured_at { 0 } else { measured_at };
        now.delay_age_ns = Some((look - since) as i64 * S / 4);
        now.lock = if (20..24).contains(&look) {
            Lock::None
        } else {
            Lock::Locked
        };
    });
    assert_eq!(last.audio, Ready::Yes);
    let mut memory = Memory::default();
    for look in 0..64 {
        let mut now = locked();
        now.now_ns += look * S / 4;
        now.status.follower.sync_count += 2 * look as u64;
        now.status.leader_syncs += 2 * look as u64;
        now.delay_age_ns = Some(look * S / 4);
        now.status.generation = u64::from(look >= 20);
        let ready = judge(&now, &mut memory).audio == Ready::Yes;
        assert!(ready || look != 19);
        unready += u32::from(look > 20 && ready);
    }
    assert_eq!(unready, 0);
    // Nor is it said at the same time that the old figure is good enough.
    let condition = run(&locked(), &mut Memory::default(), 20, |now, look| {
        now.delay_age_ns = Some(look as i64 * S / 4);
        now.unsent = [9, 0];
        now.status.generation = u64::from(look >= 20);
    });
    assert_eq!(stops(&condition), ["way_not_measured_since"]);
    assert_eq!(notes(&condition), ["cannot_send"]);
}

/// By the interval the Syncs come at, and not by what the leader states.
#[test]
fn syncs_that_stop_are_noticed_whatever_interval_is_stated() {
    for (stated, late_s) in [(-3, 3), (127, 3), (1, 3), (0, 3)] {
        let mut memory = Memory::default();
        let mut stopped = None;
        for look in 0..120 {
            let mut now = locked();
            now.now_ns += look * S / 4;
            now.delay_age_ns = Some(0);
            now.status.leader_sync_log_interval = Some(stated);
            let came = 2 * look.min(60) as u64;
            now.status.follower.sync_count += came;
            now.status.leader_syncs += came;
            now.status.leader_announces += look as u64 / 4;
            let ready = judge(&now, &mut memory).audio == Ready::Yes;
            assert!(ready || !(20..=60).contains(&look), "{stated}: {look}");
            if !ready && look > 60 {
                stopped.get_or_insert(look - 60);
            }
        }
        assert!(stopped.unwrap() <= 4 * late_s, "{stated}: {stopped:?}");
    }
}

/// "Wait" is said for a while, and then that it is not known why.
#[test]
fn wait_is_not_said_for_ever() {
    assert_eq!(stops(&after(&locking(), 14)), ["gathering"]);
    assert_eq!(stops(&after(&locking(), 16)), ["not_known_why"]);
    // With a Sync every 2 s it takes longer.
    let slow = |seconds| {
        run(&locking(), &mut Memory::default(), seconds, |now, look| {
            now.status.leader_sync_log_interval = Some(1);
            now.status.leader_syncs = 100 + look / 8;
            now.status.follower.sync_count = 100 + look / 8;
        })
    };
    assert_eq!(stops(&slow(30)), ["gathering"]);
    assert_eq!(stops(&slow(42)), ["not_known_why"]);
}

#[test]
fn a_wrong_date_stops_the_time_of_day_and_not_the_audio() {
    let mut facts = steering();
    facts.difference = Some((-37 * S, Compared::AtStart));
    let condition = after(&facts, 3);
    assert_eq!(condition.audio, Ready::Yes);
    assert_eq!(condition.time_of_day, Ready::No);
    assert_eq!(condition.compared, Compared::AtStart);
    assert_eq!(notes(&condition), ["leader_37"]);
    let good = after(&steering(), 3);
    assert_eq!((good.audio, good.time_of_day), (Ready::Yes, Ready::Yes));
}

#[test]
fn a_clock_started_to_lead_is_ready_whatever_is_in_other_domains() {
    let beside = HeardBeside::default();
    let mut facts = leading();
    facts.asked_to_lead = true;
    let condition = run(&facts, &mut Memory::default(), 8, |now, _| {
        announce(&beside, 1, 0, now.now_ns);
        now.around = beside.around();
    });
    assert_eq!(condition.audio, Ready::Yes);
    assert_eq!(notes(&condition), ["other_domain"]);
}

/// Whatever the facts are: "locked" only where the follower says so, ready
/// never beside a reason that stops it, and never unready without a reason.
#[test]
fn it_never_says_more_than_the_clock_does() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let mut ready = 0;
    for _ in 0..400 {
        let mut memory = Memory::default();
        let mut facts = match random(4) {
            0 => alone(),
            1 => leading(),
            2 => steering(),
            _ => locked(),
        };
        for _ in 0..40 {
            facts.now_ns += random(2) as i64 * S;
            let one = |n: u64| n == 0;
            facts.lock = [Lock::Locked, Lock::Locked, Lock::Unsure, Lock::None][if one(random(6)) {
                random(4) as usize
            } else {
                0
            }];
            facts.away = one(random(40));
            facts.link_up = [Some(true), None, Some(false)][if one(random(30)) { 2 } else { 0 }];
            facts.unsent = [if one(random(30)) { 5 } else { 0 }; 2];
            facts.delay_age_ns = Some(random(140) as i64 * S * random(2) as i64);
            facts.slewing = one(random(20));
            facts.card_fails = one(random(40));
            facts.off_ns = Some(random(2_000_000) as i64);
            facts.seen_off_ns = facts.off_ns.map(|off| off / 2);
            facts.status.step_held = one(random(40)).then_some(S);
            facts.status.follower.sync_count += random(9);
            facts.status.leader_syncs += random(9);
            facts.status.leader_announces += random(2);
            facts.status.delay_resps_missing += u64::from(one(random(9)));
            facts.status.leader_contested += u64::from(one(random(60)));
            facts.status.no_sync += u64::from(one(random(60)));
            facts.status.follower.jitter_ns = if one(random(30)) { 3e6 } else { 900.0 };
            let changed = PathDelayChange {
                before_ns: 21_000,
                now_ns: random(10_000_000) as i64,
                changed_at_ns: 0,
            };
            facts.status.follower.path_delay_change = one(random(3)).then_some(changed);
            facts.difference = one(random(4)).then_some((random(80) as i64 * -S, Compared::Now));
            let condition = judge(&facts, &mut memory);
            if condition.state == State::Locked {
                assert!(facts.status.role == Role::Follower && facts.lock == Lock::Locked);
                assert!(facts.status.step_held.is_none() && !facts.slewing && !facts.away);
            }
            for purpose in [Purpose::Audio, Purpose::TimeOfDay] {
                let stops = !codes(&condition, purpose, Level::Stops).is_empty();
                match condition.ready(purpose) {
                    Ready::Yes => {
                        ready += 1;
                        assert!(!stops, "{condition:?}");
                        assert!([State::Locked, State::Unsure, State::Leading]
                            .contains(&condition.state));
                        if condition.state == State::Unsure {
                            assert!(
                                purpose == Purpose::Audio && facts.seen_off_ns <= Some(S / 1_000)
                            );
                        }
                        assert!(facts.link_up != Some(false));
                        if condition.state == State::Leading {
                            assert!(facts.unsent == [0; 2]);
                        } else {
                            assert!(facts.delay_age_ns < Some(129 * S));
                        }
                    }
                    Ready::No => assert!(stops, "{condition:?}"),
                    Ready::NotSetHere => {}
                }
            }
        }
    }
    assert!(ready > 500, "{ready}");
}

#[test]
fn every_reason_has_two_plain_sentences_and_a_code_of_its_own() {
    let mut codes = BTreeSet::new();
    let mut variants = BTreeSet::new();
    for reason in Reason::one_of_each() {
        variants.insert(std::mem::discriminant(&reason).clone_hash());
        codes.insert(reason.code());
        for text in [reason.sentence(), reason.next_step()] {
            assert!(text.ends_with('.'), "{text}");
            assert!(!text.contains("  ") && !text.contains('\n'), "{text}");
            let low = text.to_lowercase();
            for word in ["accurate", "synchronised", "servo", "offset from"] {
                assert!(!low.contains(word), "{text}");
            }
        }
        // What a field says stands in the sentence, but where the sentence
        // says it in another unit.
        for (name, field) in reason.fields() {
            if let Field::Text(value) = field {
                let both = reason.sentence() + &reason.next_step();
                assert!(both.contains(&value), "{name}: {both}");
            }
        }
    }
    assert_eq!(codes.len(), variants.len());
    let states: BTreeSet<_> = State::ALL.map(State::code).into();
    assert_eq!(states.len(), State::ALL.len());
}

trait CloneHash {
    fn clone_hash(&self) -> u64;
}

impl<T: std::hash::Hash> CloneHash for T {
    fn clone_hash(&self) -> u64 {
        use std::hash::{DefaultHasher, Hasher};
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

#[test]
fn lengths_of_time_read_well() {
    let said = [
        (5 * S, "5 s"),
        (-1_240_000_000, "1.2 s"),
        (12_300_000, "12 ms"),
        (120_400, "120 µs"),
        (0, "0 µs"),
    ];
    for (ns, words) in said {
        assert_eq!(reasons::span(ns), words);
    }
}

#[test]
fn changes_are_numbered_and_a_reason_that_flaps_is_not_told() {
    let service = PtpService::unstarted(DOMAIN);
    let mut watch = Watch::new(&service);
    let mut memory = Memory::default();
    let mut look = |facts: &Facts| {
        let condition = judge(facts, &mut memory);
        watch.note_changes(&condition);
        watch.changes.back().map(|c| (c.number, c.event.clone()))
    };
    let mut facts = locked();
    look(&facts);
    for n in 0..60 {
        facts.now_ns += S / 4;
        facts.status.follower.sync_count += 2;
        facts.status.leader_syncs += 2;
        facts.status.leader_announces += 1;
        // There one look in two.
        facts.card_fell_back = n % 2 == 0;
        look(&facts);
    }
    assert_eq!(look(&facts), Some((3, Event::Ready(Purpose::Audio))));
    facts.card_fell_back = true;
    look(&facts);
    facts.now_ns += 2 * S - 1;
    facts.status.leader_syncs += 9;
    assert_eq!(look(&facts).unwrap().0, 3);
    facts.now_ns += 1;
    assert_eq!(look(&facts), Some((4, Event::Reason("stamps_soft"))));
    facts.card_fell_back = false;
    assert_eq!(look(&facts), Some((5, Event::ReasonGone("stamps_soft"))));
}
