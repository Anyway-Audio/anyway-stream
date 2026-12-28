// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Several leading ports of one clock: one time, one name and one question
//! about home for all, and nothing else in common.

use super::*;

/// A clock that leads `ports.len()` networks. Each port is asked in turn, as
/// their threads do, a little after the one before.
struct Several {
    now: i64,
    core: Arc<Mutex<Core>>,
    config: LeadConfig,
    word: HomeWord,
    ports: Vec<One>,
}

struct One {
    lead: Lead,
    others: Vec<Other>,
    out: Vec<(i64, Vec<u8>)>,
    /// It stands still until then: its thread is stuck.
    stuck: i64,
}

/// How far apart the ports' passes are.
const APART: i64 = 300_000;

impl Several {
    fn new(count: usize, config: LeadConfig) -> Several {
        let now = 1000 * S;
        let mut several = Several {
            now,
            core: Arc::new(Mutex::new(Core::new(&config, ME))),
            config,
            word: Sim::new(LeadConfig::default()).word,
            ports: Vec::new(),
        };
        for _ in 0..count {
            several.add();
        }
        several
    }

    fn add(&mut self) {
        let port = FIRST_PORT + self.ports.len() as u16;
        let me = PortIdentity { clock: ME, port };
        let (core, config) = (self.core.clone(), self.config.clone());
        let mut lead = Lead::new(core, config, 110, 1, me, u64::from(port), self.now);
        lead.foot(true, None, self.now);
        self.ports.push(One {
            lead,
            others: Vec::new(),
            out: Vec::new(),
            stuck: 0,
        });
    }

    /// All give home's time.
    fn giving(count: usize, config: LeadConfig) -> Several {
        let mut several = Several::new(count, config);
        several.home(leader(1, 0), HOME);
        several.run(20 * S);
        several.are("G".repeat(count));
        several.forget();
        several
    }

    fn forget(&mut self) {
        self.ports.iter_mut().for_each(|port| port.out.clear());
    }

    fn are(&self, want: impl AsRef<str>) {
        let states: String = self.ports.iter().map(|p| letter(p.lead.state)).collect();
        assert_eq!(states, want.as_ref());
    }

    fn home(&mut self, leader: HomeLeader, ahead: i64) {
        if self.word.time.is_some_and(|time| time.ptp_ref != ahead) {
            self.word.generation += 1;
        }
        self.word.number += 1;
        self.word.time = Some(ClockModel::fixed(0, ahead));
        self.word.leader = Some(leader);
    }

    fn home_lost(&mut self) {
        self.word.number += 1;
        self.word.time = None;
        self.word.leader = None;
    }

    fn run(&mut self, ns: i64) {
        self.run_by(ns, 25 * MS);
    }

    fn run_by(&mut self, ns: i64, step: i64) {
        let until = self.now + ns;
        while self.now < until {
            self.now += step;
            for n in 0..self.ports.len() {
                self.pass(n, self.now + n as i64 * APART, step);
            }
        }
    }

    fn pass(&mut self, n: usize, now: i64, step: i64) {
        let one = &mut self.ports[n];
        if now < one.stuck {
            return;
        }
        for other in &mut one.others {
            if self.now % (S / 8) >= step {
                continue;
            }
            if self.now % S < step && other.announces {
                other.sequence = other.sequence.wrapping_add(1);
                one.lead.hear(&other.announcement(), now, None);
            }
            if other.syncs {
                let origin_ns = now + other.ahead - 30_000;
                let sync = Message::Sync { origin_ns };
                let sync = ptp::write(&other.header(SYNC), &sync).unwrap();
                one.lead.hear(&sync, now, None);
            }
        }
        one.lead.tick(self.word.clone(), now);
        for transmit in one.lead.poll(now) {
            let report = transmit.report;
            one.out.push((now, transmit.bytes));
            if let Some(Sent::Sync(sequence)) = report {
                one.lead.tick(self.word.clone(), now);
                let follow_up = one.lead.sent(sequence, now);
                one.out.extend(follow_up.map(|bytes| (now, bytes)));
            }
        }
    }

    /// The times port `n` gave, less the local clock.
    fn times(&self, n: usize) -> Vec<(i64, i64)> {
        let time = |(at, bytes): &(i64, Vec<u8>)| match ptp::parse(bytes).unwrap().1 {
            Message::FollowUp { precise_origin_ns } => Some((*at, precise_origin_ns - at)),
            _ => None,
        };
        self.ports[n].out.iter().filter_map(time).collect()
    }

    /// The names port `n` gave, without repetitions.
    fn names(&self, n: usize) -> Vec<ClockIdentity> {
        let name = |(_, bytes): &(i64, Vec<u8>)| match ptp::parse(bytes).unwrap().1 {
            Message::Announce(says) => Some(says.grandmaster),
            _ => None,
        };
        let mut names: Vec<_> = self.ports[n].out.iter().filter_map(name).collect();
        names.dedup();
        names
    }

    fn asked(&self) -> Vec<Option<Question>> {
        self.ports.iter().map(|port| port.lead.asks).collect()
    }

    fn yes(&mut self, n: usize) -> bool {
        let asked = self.ports[n].lead.asks.expect("asks");
        self.ports[n].lead.answer(Answer::Yes(asked), self.now)
    }

    /// Everybody's question is one, and there is one.
    fn one_question(&self) -> Question {
        let asked: Vec<Question> = self.asked().into_iter().flatten().collect();
        assert_eq!(asked.len(), self.ports.len());
        assert!(asked.iter().all(|other| other.is_one_with(&asked[0])));
        asked[0]
    }
}

/// Held for 12 hours, by a clock whose rate is not the local one's, noticed by
/// each port at another moment, one of them much later: one line.
#[test]
fn all_networks_have_one_time_while_it_is_held_too() {
    for count in [2, 3, 8] {
        let mut several = Several::giving(count, LeadConfig::default());
        let line = ClockModel {
            local_ref: several.now,
            ptp_ref: several.now + HOME,
            drift: 23.4e-6,
        };
        several.word.time = Some(line);
        several.word.drift = 23.4e-6;
        several.run(S);
        several.ports[1].stuck = several.now + 3 * S;
        several.home_lost();
        several.run(10 * S);
        several.are("H".repeat(count));
        several.run_by(12 * 3600 * S, 10 * S);
        several.forget();
        several.run(S);
        let mut most = 0;
        for n in 0..count {
            let times = several.times(n);
            assert_eq!(times.len(), 8);
            for (at, ahead) in times {
                most = most.max((ahead + at - line.ptp_ns(at)).abs());
            }
        }
        // Each is on the line that home had, 12 hours on, and so on one line.
        assert!(most <= 2, "{most} ns");
        // They are numbered from 2.
        for (n, port) in several.ports.iter().enumerate() {
            let header = ptp::parse(&port.out[0].1).unwrap().0;
            assert_eq!(usize::from(header.source.port), n + 2);
        }
    }
}

/// A port that did not see home lost, back and stepped goes on with the time
/// the others have by then, not with the one from before.
#[test]
fn a_port_that_stood_still_takes_the_time_the_others_have() {
    let mut several = Several::giving(3, LeadConfig::default());
    several.ports[2].stuck = several.now + 30 * S;
    several.home(leader(1, 0), HOME + 3 * S);
    several.run(20 * S);
    several.home_lost();
    several.run(5 * S);
    several.are("HHG");
    several.run(6 * S);
    several.are("HHH");
    let (_, ahead) = several.times(2)[several.times(2).len() - 1];
    assert_eq!(ahead, HOME + 3 * S);
    // Under its own name, as the others.
    assert_eq!(several.names(2).last(), Some(&ME));
}

/// A port that was quiet may begin in the very pass in which home's time is
/// another one, the one that its own network has. It is the first to see it,
/// and does not take the others along before the lock has stood.
#[test]
fn a_port_that_begins_takes_no_other_along() {
    let quiet = || {
        let mut several = Several::giving(2, LeadConfig::default());
        several.ports[0].others.push(Other::better(HOME + 3 * S));
        several.run(5 * S);
        several.are("QG");
        several.ports[0].others.clear();
        several
    };
    let mut first_to_see = 0;
    for pass in 0..80 {
        let mut several = quiet();
        several.run(4 * S + pass * 25 * MS);
        if several.ports[0].lead.state != LeadState::Quiet {
            break;
        }
        several.home(leader(1, 0), HOME + 3 * S);
        let from = several.now;
        several.run(25 * MS);
        first_to_see += u32::from(several.ports[0].lead.state != LeadState::Quiet);
        several.run(40 * S);
        several.are("GG");
        let stepped = several.times(1).into_iter().find(|(_, a)| *a != HOME);
        assert!(stepped.unwrap().0 - from >= 16 * S, "pass {pass}");
    }
    assert_eq!(first_to_see, 1);
}

/// Nor does it wait for one that stands still.
#[test]
fn a_port_that_begins_does_not_wait_for_one_that_stands_still() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.ports[0].others.push(Other::better(HOME + 3 * S));
    several.run(5 * S);
    several.ports[0].others.clear();
    several.home(leader(1, 0), HOME + 3 * S);
    several.ports[1].stuck = several.now + 20 * S;
    several.run(12 * S);
    several.are("GG");
    several.run(10 * S);
    several.are("GG");
    let [a, b] = [0, 1].map(|n| several.times(n).last().unwrap().1);
    assert_eq!((a, b), (HOME + 3 * S, HOME + 3 * S));
}

/// Set to ask, the one that stood still asks for its network when it wakes, if
/// the others went on without a yes that was for it too.
#[test]
fn a_port_that_stood_still_asks_what_it_was_to_ask() {
    let config = LeadConfig {
        comes_back: ComesBack::Ask,
        ..LeadConfig::default()
    };
    for yes in [false, true] {
        let mut several = Several::giving(2, config.clone());
        several.home(leader(1, 0), HOME + 3 * S);
        several.run(S);
        several.are("HH");
        if yes {
            assert!(several.yes(0));
        }
        several.ports[1].stuck = several.now + 40 * S;
        if !yes {
            // The first is joined anew, which is a yes for its network.
            several.ports[0].lead.end(several.now);
            several.run(S);
            assert!(several.ports[0].lead.answer(Answer::Join, several.now));
        }
        several.run(30 * S);
        several.are("GH");
        several.run(12 * S);
        if yes {
            several.are("GG");
            continue;
        }
        several.are("GA");
        assert!(several.times(1).iter().all(|(_, ahead)| *ahead == HOME));
        assert!(several.yes(1));
        several.run(S);
        several.are("GG");
    }
}

#[test]
fn a_jump_of_homes_time_is_asked_about_once_for_all() {
    let config = LeadConfig {
        comes_back: ComesBack::Ask,
        ..LeadConfig::default()
    };
    let mut several = Several::giving(3, config);
    several.home(leader(1, 0), HOME + 3 * S);
    several.run(20 * S);
    several.are("HHH");
    let Question::Jump(jump) = several.one_question() else {
        panic!("a jump")
    };
    assert_eq!((jump.ns, jump.doubt), (Some(3 * S), None));
    // The cable of one is out for a moment. It begins with a look, and asks
    // nothing of its own while the others wait.
    several.ports[2].lead.foot(false, None, several.now);
    several.ports[2].lead.foot(true, None, several.now);
    several.run(10 * S);
    several.are("HHW");
    assert_eq!(several.asked()[2], None);
    assert!(several.yes(1));
    several.run(S);
    several.are("GGG");
    assert_eq!(several.asked(), [None; 3]);
    let steps: Vec<i64> = (0..3)
        .map(|n| {
            let times = several.times(n);
            times.iter().find(|(_, ahead)| *ahead != HOME).unwrap().0
        })
        .collect();
    assert!(steps[1] - steps[0] <= S / 8 && steps[2] - steps[0] <= S / 8);
}

/// A yes counts in a network that only looks at that moment.
#[test]
fn a_yes_is_for_the_networks_that_look_too() {
    let config = LeadConfig {
        comes_back: ComesBack::Ask,
        ..LeadConfig::default()
    };
    let mut several = Several::giving(2, config);
    several.home(leader(1, 0), HOME + 3 * S);
    several.run(20 * S);
    several.ports[1].lead.foot(false, None, several.now);
    several.ports[1].lead.foot(true, None, several.now);
    several.run(2 * S);
    several.are("HL");
    assert!(several.yes(0));
    several.run(5 * S);
    several.are("GG");
    // And where both ask on their own, one after a look as the other.
    several.home(leader(1, 0), HOME);
    several.run(20 * S);
    for n in 0..2 {
        several.ports[n].lead.foot(false, None, several.now);
        several.ports[n].lead.foot(true, None, several.now);
    }
    several.run(7 * S);
    several.are("AA");
    several.one_question();
    assert!(several.yes(1));
    several.run(S);
    several.are("GG");
}

/// Another time in one network is that network's affair.
#[test]
fn a_question_about_one_network_is_not_one_for_all() {
    let config = LeadConfig {
        comes_back: ComesBack::Ask,
        ..LeadConfig::default()
    };
    let mut several = Several::giving(2, config);
    let before = several.ports[0].out.len();
    several.ports[1].others.push(Other::better(HOME + 7 * S));
    several.run(5 * S);
    several.are("GQ");
    several.ports[1].others.clear();
    several.run(10 * S);
    several.are("GA");
    assert_eq!(several.asked()[0], None);
    assert!(several.yes(1));
    several.run(S);
    several.are("GG");
    assert_eq!(several.names(0), [id(1)]);
    assert!(several.ports[0].out.len() > before);
}

/// Is this still home? One answer.
#[test]
fn home_that_is_not_recognised_is_asked_about_once() {
    let seen = |home: u8| {
        let leaders = vec![id(home)];
        let home = NetworkSeen {
            leaders,
            ..NetworkSeen::default()
        };
        BothSeen {
            home,
            ..BothSeen::default()
        }
    };
    let config = LeadConfig {
        seen: Some(seen(9)),
        ..LeadConfig::default()
    };
    let mut several = Several::new(3, config);
    several.home(leader(1, 0), HOME);
    several.run(70 * S);
    several.are("AAA");
    assert_eq!(several.one_question(), Question::HomeNotKnown);
    assert!(several.yes(2));
    several.run(8 * S);
    // Its networks' time is not known after a start: that goes on by itself.
    several.are("GGG");
}

/// What befalls one port, or two at once, changes not one byte that another
/// sends, nor when.
#[test]
fn a_disturbed_port_changes_nothing_of_the_others() {
    type Fault = fn(&mut One, i64);
    let faults: [Fault; 7] = [
        |port, now| port.lead.foot(false, None, now),
        |port, _| port.others.push(Other::better(HOME + S)),
        |port, _| port.others.push(Other::device(HOME - S)),
        |port, now| port.stuck = now + 20 * S,
        |port, now| port.lead.end(now),
        |port, now| port.lead.close(now),
        |port, now| {
            // Its name, taken by another, and a crowd of clocks.
            for n in 0..200u8 {
                let mut other = Other::device(HOME + i64::from(n) * S);
                other.from.clock.0[1] = n;
                port.lead.hear(&other.announcement(), now, None);
                other.from = PortIdentity { clock: ME, port: 1 };
                other.sequence = u16::from(n);
                port.lead.hear(&other.announcement(), now, None);
            }
        },
    ];
    let run = |fault: &dyn Fn(&mut Several)| {
        let mut several = Several::giving(3, LeadConfig::default());
        fault(&mut several);
        several.run(5 * S);
        // Home goes on too: lost, back, and with another time.
        several.home_lost();
        several.run(10 * S);
        several.home(leader(1, 0), HOME + 200);
        several.run(5 * S);
        several.home(leader(2, 1), HOME + 3 * S);
        several.run(30 * S);
        std::mem::take(&mut several.ports[0].out)
    };
    let calm = run(&|_| {});
    assert!(calm.len() > 700);
    for (a, first) in faults.iter().enumerate() {
        for (b, second) in faults.iter().enumerate() {
            let disturbed = run(&|several| {
                let now = several.now;
                first(&mut several.ports[1], now);
                second(&mut several.ports[2], now);
            });
            assert!(disturbed == calm, "faults {a} and {b}");
        }
    }
}

/// A port given up leaves the others their list of clocks, and their lock
/// against circles.
#[test]
fn a_port_that_ends_leaves_the_others_their_path_list() {
    let mut several = Several::giving(3, LeadConfig::default());
    several.ports[1].lead.close(several.now);
    several.forget();
    several.run(3 * S);
    several.are("GOG");
    for n in [0, 2] {
        let mut announced = 0;
        for (_, bytes) in &several.ports[n].out {
            if ptp::parse(bytes).unwrap().0.message_type == ptp::ANNOUNCE {
                assert_eq!(Path::of(bytes).unwrap().clocks(), [ME]);
                announced += 1;
            }
        }
        assert_eq!(announced, 3);
    }
    // The last one that goes takes the time with it.
    several.ports[0].lead.close(several.now);
    several.ports[2].lead.close(several.now);
    assert!(lock(&several.core).given.is_none());
}

/// What is heard with the number of another of this clock's ports is no twin.
#[test]
fn another_port_of_its_own_is_no_twin() {
    let mut several = Several::giving(2, LeadConfig::default());
    let mut echo = Other::device(HOME);
    echo.from = PortIdentity { clock: ME, port: 3 };
    several.ports[0].others.push(echo);
    several.run(10 * S);
    several.are("GG");
    // Of home's word each takes what is of itself.
    several.ports[0].others.clear();
    several.word.own_ports = vec![(3, several.now)];
    several.run(S);
    several.are("GO");
}

// --------------------------------------------------- a jump in doubt (1.4, 1.5)

fn worse(gm: u8) -> HomeLeader {
    let mut leader = leader(gm, 0);
    leader.announce.clock_class = 248;
    leader.flags = 0x0008;
    leader
}

#[test]
fn a_clock_that_comes_back_worse_and_far_off_is_asked_about() {
    let year_1970 = HOME - 900_000 * S;
    for unattended in [false, true] {
        let config = LeadConfig {
            unattended,
            ..LeadConfig::default()
        };
        let mut several = Several::giving(3, config);
        several.home_lost();
        several.run(8 * S);
        // This computer's clock leads home meanwhile, with the same time.
        several.word.serving = true;
        several.word.time = Some(ClockModel::fixed(0, HOME));
        several.run(20 * S);
        several.are("GGG");
        several.word.serving = false;
        several.home(worse(1), year_1970);
        several.run(60 * S);
        if unattended {
            several.are("GGG");
            assert_eq!(several.times(0).last().unwrap().1, year_1970);
            continue;
        }
        several.are("HHH");
        let Question::Jump(jump) = several.one_question() else {
            panic!("a jump")
        };
        assert_eq!(jump.doubt, Some(JumpDoubt::Worse));
        // It finds its satellites: right again, and no question.
        several.home(leader(1, 0), HOME + 100);
        several.run(S);
        several.are("GGG");
        assert_eq!(several.asked(), [None; 3]);
        // Once more, and a person says yes: then that is home's time.
        several.home(worse(1), year_1970);
        several.run(20 * S);
        assert!(several.yes(0));
        several.run(S);
        several.are("GGG");
        assert_eq!(several.times(2).last().unwrap().1, year_1970);
    }
}

/// Worse with the same time, or far off and as good: as ever.
#[test]
fn only_both_together_are_asked_about() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(worse(1), HOME + 1000);
    several.run(S);
    several.are("GG");
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(leader(2, 0), HOME + 3 * S);
    several.run(15 * S);
    several.are("HH");
    several.run(2 * S);
    several.are("GG");
}

/// The question outlives a break of the cable: alone, a port asks it too.
#[test]
fn a_doubt_is_not_forgotten_by_a_break_of_the_cable() {
    let mut several = Several::giving(1, LeadConfig::default());
    several.home(worse(1), HOME + 3 * S);
    several.run(10 * S);
    several.ports[0].lead.foot(false, None, several.now);
    several.ports[0].lead.foot(true, None, several.now);
    several.run(30 * S);
    several.are("A");
    assert!(several.yes(0));
    several.run(S);
    several.are("G");
}

#[test]
fn the_third_jump_within_ten_minutes_is_asked_about() {
    for (apart, asks) in [(100 * S, true), (310 * S, false)] {
        let mut several = Several::giving(2, LeadConfig::default());
        for n in 1..=3 {
            several.are("GG");
            several.home(leader(1, 0), HOME + n * 3 * S);
            several.run(apart);
        }
        if !asks {
            several.are("GG");
            continue;
        }
        several.are("HH");
        let Question::Jump(jump) = several.one_question() else {
            panic!("a jump")
        };
        assert_eq!(jump.doubt, Some(JumpDoubt::Again));
        assert!(several.yes(1));
        several.run(S);
        several.are("GG");
        // A person has seen it: counted from there.
        several.home(leader(1, 0), HOME);
        several.run(20 * S);
        several.are("GG");
    }
}

/// Joining one more network is a yes for that one. It says nothing of the
/// jumps that the others have seen.
#[test]
fn a_network_joined_between_two_jumps_does_not_reset_their_count() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(leader(1, 0), HOME + 3 * S);
    several.run(30 * S);
    several.home(leader(1, 0), HOME + 6 * S);
    several.run(30 * S);
    several.add();
    several.run(30 * S);
    several.are("GGG");
    several.home(leader(1, 0), HOME + 9 * S);
    several.run(30 * S);
    several.are("HHH");
    several.one_question();
}

/// A word that was asked for earlier and comes later changes nothing.
#[test]
fn an_older_word_is_not_taken() {
    let mut several = Several::giving(2, LeadConfig::default());
    let old = several.word.clone();
    let before = several.now;
    several.home(leader(1, 0), HOME + 3 * S);
    several.run(S);
    several.are("HH");
    several.ports[1].lead.tick(old, before);
    several.are("HH");
    assert_eq!(lock(&several.core).word.as_ref().unwrap().generation, 1);
}

/// What was known of home's clock is not forgotten because a lesser one had the
/// same time for a while: a standby, or the clock itself without satellites.
#[test]
fn the_best_that_stood_is_what_a_jump_is_weighed_against() {
    let year_1970 = HOME - 900_000 * S;
    let with = |class: u8, flags: u16| {
        let mut leader = leader(1, 0);
        (leader.announce.clock_class, leader.flags) = (class, flags);
        leader
    };
    let before = [
        vec![worse(9)],
        vec![with(7, 0x3c), with(52, 0x08), with(248, 0x08)],
    ];
    for clocks in before {
        let mut several = Several::giving(3, LeadConfig::default());
        for clock in clocks {
            several.home(clock, HOME + 100);
            several.run(30 * S);
            several.are("GGG");
        }
        several.home(worse(1), year_1970);
        several.run(60 * S);
        several.are("HHH");
        assert_eq!(doubt(&several), Some(JumpDoubt::Worse));
        for n in 0..3 {
            assert!(several.times(n).iter().all(|(_, a)| a - HOME <= 100));
        }
        // A yes is one to this clock as it is: no more is asked of it.
        assert!(several.yes(1));
        several.run(S);
        several.are("GGG");
        several.home(worse(1), year_1970 + 3 * S);
        several.run(20 * S);
        several.are("GGG");
    }
}

/// A lower class alone is worse, and so is time that is no longer traceable.
#[test]
fn either_sign_of_a_worse_clock_is_enough() {
    for (class, flags) in [(248, 0x003c), (7, 0x003c), (6, 0x002c)] {
        let mut several = Several::giving(2, LeadConfig::default());
        let mut clock = leader(1, 0);
        (clock.announce.clock_class, clock.flags) = (class, flags);
        several.home(clock, HOME + 3 * S);
        several.run(30 * S);
        several.are("HH");
        assert_eq!(doubt(&several), Some(JumpDoubt::Worse), "{class} {flags:x}");
    }
}

/// Away for long, a clock is not where its last line says to the millisecond,
/// as the computer's crystal has drifted. That is no jump.
#[test]
fn what_the_crystal_drifted_meanwhile_is_no_jump() {
    for (off, asks) in [(8 * MS, false), (15 * MS, true)] {
        let mut several = Several::giving(2, LeadConfig::default());
        several.home_lost();
        several.run_by(1000 * S, 100 * MS);
        several.are("HH");
        several.home(worse(1), HOME + off);
        several.run(20 * S);
        several.are(if asks { "HH" } else { "GG" });
    }
}

/// A question that stands is not answered by waiting: what the crystal may have
/// drifted counts up to the moment the doubt began, and no longer.
#[test]
fn a_question_does_not_answer_itself() {
    for off in [5 * MS, 100 * MS, 3 * S] {
        let mut several = Several::giving(2, LeadConfig::default());
        several.home(worse(9), HOME + off);
        several.run(20 * S);
        several.are("HH");
        several.run_by(10 * 24 * HOUR, S);
        several.are("HH");
        assert_eq!(doubt(&several), Some(JumpDoubt::Worse), "{off}");
        // Neither by a better clock that shows itself for a moment, nor by a loss.
        several.home(leader(2, 0), HOME + 3 * off);
        several.run(5 * S);
        several.home_lost();
        several.run(60 * S);
        several.home(worse(9), HOME + off);
        several.run(60 * S);
        several.are("HH");
        // The clock that is right ends it, and so does a person.
        several.home(leader(1, 0), HOME + 100);
        several.run(20 * S);
        several.are("GG");
        several.home(worse(9), HOME + off);
        several.run(20 * S);
        assert!(several.yes(1));
        several.run(S);
        several.are("GG");
    }
}

/// With a leader that is asked about because it jumps again and again, too.
#[test]
fn a_question_about_a_leader_that_jumps_does_not_answer_itself() {
    let mut several = Several::giving(2, LeadConfig::default());
    for n in 1..=3 {
        several.home(leader(1, 0), HOME + n * 20 * MS);
        several.run(30 * S);
    }
    several.are("HH");
    several.run_by(24 * HOUR, S);
    several.are("HH");
    assert_eq!(doubt(&several), Some(JumpDoubt::Again));
}

const HOUR: i64 = 3600 * S;

/// It ends by itself when the leader has been steady for an hour, and gives a
/// time that this computer's crystal may have left: the clock is right, and
/// only the held time has drifted.
#[test]
fn a_leader_that_jumped_and_is_steady_for_an_hour_is_believed_again() {
    let jumps = || {
        let mut several = Several::giving(2, LeadConfig::default());
        for n in 1..=3 {
            several.home(leader(1, 0), HOME + n * 20 * MS);
            several.run(30 * S);
        }
        several.are("HH");
        several.run_by(HOUR, S);
        several.are("HH");
        several
    };
    let classed = |class, flags| {
        let mut leader = leader(1, 0);
        (leader.announce.clock_class, leader.flags) = (class, flags);
        leader
    };
    // What is held is HOME + 40 ms.
    let right = HOME + 47 * MS;
    // Class 7 is class 6 in holdover, within its limits.
    for class in [6, 7] {
        let mut several = jumps();
        several.home(classed(class, leader(1, 0).flags), right);
        several.run_by(HOUR - 60 * S, S);
        several.are("HH");
        assert_eq!(doubt(&several), Some(JumpDoubt::Again));
        several.run_by(120 * S, S);
        several.are("GG");
        // It stands from here on: what was best is still known.
        several.home(worse(9), right + 3 * S);
        several.run(30 * S);
        assert_eq!(doubt(&several), Some(JumpDoubt::Worse));
    }
    // A worse clock, one that says no longer that it is traceable, and a time
    // that no crystal explains: these are asked about for as long as it takes.
    let flags = leader(1, 0).flags;
    for (leader, ahead) in [
        (classed(52, flags), right),
        (classed(248, flags), right),
        (classed(7, 0x0008), right),
        (classed(6, flags), right + 3 * S),
        (classed(6, flags), right + 60 * MS),
    ] {
        let mut several = jumps();
        several.home(leader, ahead);
        several.run_by(10 * 24 * HOUR, S);
        several.are("HH");
        assert_eq!(doubt(&several), Some(JumpDoubt::Again));
    }
    // The hour begins anew with a jump and with a loss.
    for lost in [false, true] {
        let mut several = jumps();
        several.home(leader(1, 0), right);
        several.run_by(HOUR - 60 * S, S);
        if lost {
            several.home_lost();
            several.run(20 * S);
        }
        several.home(leader(1, 0), right + if lost { 0 } else { 5 * MS });
        several.run_by(HOUR - 60 * S, S);
        several.are("HH");
        several.run_by(120 * S, S);
        several.are("GG");
    }
}

/// A better clock that shows itself for a second with the time in question, so
/// that nothing steps, does not end the question, before a sleep or after it.
#[test]
fn a_good_clock_seen_for_a_second_does_not_end_the_question() {
    for slept in [false, true] {
        let mut several = Several::giving(2, LeadConfig::default());
        several.home(worse(9), HOME + 3 * S);
        several.run(30 * S);
        several.word.resumes += u64::from(slept);
        several.run(30 * S);
        let asks = if slept { "AA" } else { "HH" };
        several.are(asks);
        several.home(leader(1, 0), HOME + 3 * S);
        several.run(S);
        several.are(asks);
        several.home(worse(9), HOME + 3 * S);
        several.run(60 * S);
        several.are(asks);
        assert_eq!(doubt(&several), Some(JumpDoubt::Worse));
        // Once it has stood for as long as any other, it does.
        several.home(leader(1, 0), HOME + 3 * S);
        several.run(15 * S);
        several.are(asks);
        several.run(2 * S);
        several.are("GG");
    }
}

/// A yes while this computer's own clock leads home is to the time, and says
/// nothing of how good a clock has to be: the best that stood is kept.
#[test]
fn a_yes_while_the_own_clock_leads_keeps_the_best_that_stood() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(worse(9), HOME + 3 * S);
    several.run(30 * S);
    several.word.serving = true;
    several.run(5 * S);
    several.are("HH");
    assert!(several.yes(0));
    several.run(5 * S);
    several.are("GG");
    several.word.serving = false;
    several.home(worse(8), HOME + 5 * S);
    several.run(30 * S);
    several.are("HH");
    assert_eq!(doubt(&several), Some(JumpDoubt::Worse));
}

/// The best clock that stood is forgotten once a lesser one, or this computer's
/// own, has led home for 24 h in a row with the same time.
#[test]
fn the_best_that_stood_is_forgotten_after_a_day_on_a_lesser_clock() {
    for own in [false, true] {
        for (hours, asks) in [(23, true), (25, false)] {
            let mut several = Several::giving(2, LeadConfig::default());
            several.home(worse(9), HOME + 100);
            several.word.serving = own;
            several.run_by(hours * HOUR, S);
            several.are("GG");
            several.word.serving = false;
            several.home(worse(9), HOME + 20 * MS);
            several.run(30 * S);
            several.are(if asks { "HH" } else { "GG" });
        }
    }
}

/// In a row: the better clock, a loss, a doubt or a sleep in between, and the
/// day begins anew.
#[test]
fn a_day_on_a_lesser_clock_is_one_in_a_row() {
    for between in 0..4 {
        let mut several = Several::giving(2, LeadConfig::default());
        several.home(worse(9), HOME + 100);
        several.run_by(20 * HOUR, S);
        match between {
            0 => several.home(leader(1, 0), HOME + 100),
            1 => several.home_lost(),
            2 => several.home(worse(9), HOME + 20 * MS),
            _ => several.word.resumes += 1,
        }
        several.run(30 * S);
        several.home(worse(9), HOME + 100);
        several.run(60 * S);
        several.are("GG");
        several.run_by(20 * HOUR, S);
        several.home(worse(9), HOME + 20 * MS);
        several.run(30 * S);
        several.are("HH");
        // The day begins again after it, and ends.
        several.home(worse(9), HOME + 100);
        several.run_by(25 * HOUR, S);
        several.home(worse(9), HOME + 20 * MS);
        several.run(30 * S);
        several.are("GG");
    }
}

/// What is known after the day is the best of that day, not its last word.
#[test]
fn after_the_day_the_best_of_it_stands() {
    let mut several = Several::giving(2, LeadConfig::default());
    let mut middling = leader(9, 0);
    (middling.announce.clock_class, middling.flags) = (52, 0x0008);
    several.home(middling, HOME + 100);
    several.run_by(12 * HOUR, S);
    several.home(worse(9), HOME + 100);
    several.run_by(13 * HOUR, S);
    several.home(worse(9), HOME + 20 * MS);
    several.run(30 * S);
    several.are("HH");
}

/// A network whose cable was out while the question stood, and one that is
/// joined meanwhile, get nothing until it is answered, and that shows.
#[test]
fn who_comes_while_it_is_asked_waits_for_the_answer() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(worse(1), HOME + 3 * S);
    several.run(20 * S);
    several.are("HH");
    let now = several.now;
    several.ports[1].lead.foot(false, None, now);
    several.ports[1].lead.foot(true, None, now);
    several.add();
    several.forget();
    several.run_by(HOUR, 100 * MS);
    several.are("HWW");
    for n in [1, 2] {
        let status = several.ports[n].lead.status(several.now);
        assert!(matches!(status.why, LeadWhy::HomeJumped(_)), "{status:?}");
        assert!(several.times(n).is_empty());
    }
    assert!(several.yes(0));
    several.run(S);
    several.are("GGG");
}

/// A restart forgets what stood, and what was agreed: it counts as a yes.
#[test]
fn a_restart_counts_as_a_yes() {
    for comes_back in [ComesBack::ByItself, ComesBack::Ask] {
        let config = LeadConfig {
            comes_back,
            ..LeadConfig::default()
        };
        let mut several = Several::giving(2, config.clone());
        several.home(worse(1), HOME + 3 * S);
        several.run(20 * S);
        several.are("HH");
        let mut anew = Several::new(2, config);
        anew.word = several.word.clone();
        anew.run(40 * S);
        anew.are("GG");
        assert_eq!(anew.times(1).last().unwrap().1, HOME + 3 * S);
    }
}

/// One jump, and one port whose word of home was asked for before it and taken
/// after another's: one jump still.
#[test]
fn two_ports_that_cross_make_one_jump_of_it() {
    let mut several = Several::giving(2, LeadConfig::default());
    let old = several.word.clone();
    several.home(leader(1, 0), HOME + 3 * S);
    let (new, now) = (several.word.clone(), several.now);
    several.ports[0].lead.tick(new, now + MS);
    several.ports[1].lead.tick(old, now + MS + 1000);
    several.now += 2 * MS;
    several.run(15 * S);
    several.are("HH");
    assert_eq!(several.asked(), [None; 2]);
    several.run(2 * S);
    several.are("GG");
}

/// Its cable out for a moment while a person is asked, a port has no time to
/// hold and asks. When home is right again there is nothing to ask, as for one
/// that holds.
#[test]
fn a_port_that_asks_goes_on_when_home_is_right_again() {
    for (count, ask) in [(1, false), (2, false), (1, true), (2, true)] {
        for later in [0, 3600 * S] {
            let config = LeadConfig {
                comes_back: if ask {
                    ComesBack::Ask
                } else {
                    ComesBack::ByItself
                },
                ..LeadConfig::default()
            };
            let mut several = Several::giving(count, config);
            several.home(worse(1), HOME - 900_000 * S);
            several.run(20 * S);
            for port in &mut several.ports {
                port.lead.foot(false, None, several.now);
                port.lead.foot(true, None, several.now);
            }
            several.run(10 * S);
            several.are("A".repeat(count));
            several.run_by(later, 100 * MS);
            several.home(leader(1, 0), HOME);
            several.run(17 * S);
            if ask && later > 0 {
                // Its network's time is not known any more: that is asked too.
                assert_eq!(doubt(&several), None);
                continue;
            }
            several.are("G".repeat(count));
            assert_eq!(several.times(0).last().unwrap().1, HOME);
        }
    }
}

/// Asleep while a person is asked, or while home's clock restarts in 1970: it
/// asks when it wakes. A time that went back shows that it is not the one that
/// stood, though nobody knows how long the sleep was.
#[test]
fn a_sleep_does_not_answer_the_question() {
    let year_1970 = HOME - 900_000 * S;
    for asked_before in [true, false] {
        let mut several = Several::giving(2, LeadConfig::default());
        if asked_before {
            several.home(worse(1), year_1970);
            several.run(30 * S);
            several.are("HH");
        }
        several.word.resumes += 1;
        several.home(worse(1), year_1970);
        several.forget();
        several.run(60 * S);
        several.are("AA");
        assert_eq!(doubt(&several), Some(JumpDoubt::Worse));
        assert_eq!(several.ports[0].out.len(), 0);
        // Home is right again. The computer slept, so its time is ahead.
        several.home(leader(1, 0), HOME + 5000 * S);
        several.run(17 * S);
        several.are("GG");
    }
    // Ahead by 3 s, which the sleep may explain: it was asked before it.
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(worse(1), HOME + 3 * S);
    several.run(30 * S);
    several.word.resumes += 1;
    several.home(worse(1), HOME + 5000 * S);
    several.forget();
    several.run(60 * S);
    several.are("AA");
    assert_eq!(doubt(&several), Some(JumpDoubt::Worse));
    assert_eq!(several.ports[0].out.len(), 0);
    // The clock that led before leads still, or a lesser one with a time that
    // may be right: nothing to ask.
    for clock in [leader(1, 0), worse(1)] {
        let mut several = Several::giving(2, LeadConfig::default());
        several.word.resumes += 1;
        several.home(clock, HOME + 5000 * S);
        several.run(30 * S);
        several.are("GG");
    }
}

/// The local clock may have stood still: no line from before a sleep holds,
/// also not for the port that wakes first.
#[test]
fn a_sleep_ends_the_time_given_at_once() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.word.resumes += 1;
    several.ports[1].stuck = several.now + S;
    several.run(100 * MS);
    assert!(lock(&several.core).given.is_none());
    several.run(20 * S);
    several.are("GG");
}

/// A clock whose rate is not that of the time held: the figure moves all the
/// time, and the jump is the same.
#[test]
fn a_yes_counts_while_the_figure_moves() {
    let drifting = || {
        let mut several = Several::giving(2, LeadConfig::default());
        several.home(worse(1), HOME - 900_000 * S);
        several.word.time = Some(ClockModel {
            local_ref: several.now,
            ptp_ref: several.now + HOME - 900_000 * S,
            drift: 200e-6,
        });
        several
    };
    // Before the lock has stood.
    let mut several = drifting();
    several.run(S);
    assert!(several.yes(0));
    several.run(17 * S);
    several.are("GG");
    // Not when it jumps, though home's clock counts no step.
    let mut several = drifting();
    several.run(S);
    assert!(several.yes(0));
    several.word.time.as_mut().unwrap().ptp_ref += 500 * S;
    several.run(17 * S);
    several.are("HH");
    // And to what was read a while ago.
    let mut several = drifting();
    several.run(17 * S);
    let read = several.asked()[0].expect("asks");
    several.run(60 * S);
    assert_ne!(several.asked()[0], Some(read));
    let now = several.now;
    assert!(several.ports[0].lead.answer(Answer::Yes(read), now));
    several.run(S);
    several.are("GG");
}

/// A network joined while home's clock is in doubt: whoever joined it has not
/// seen that, and is asked. Nor is it a yes for the others.
#[test]
fn joining_is_no_yes_to_a_clock_in_doubt() {
    let mut several = Several::giving(2, LeadConfig::default());
    several.home(worse(1), HOME - 900_000 * S);
    several.run(30 * S);
    for port in &mut several.ports {
        port.lead.foot(false, None, several.now);
        port.lead.foot(true, None, several.now);
    }
    several.run(10 * S);
    several.are("AA");
    several.add();
    several.run(30 * S);
    several.are("AAA");
    for asked in several.asked() {
        // By how much the new network's time jumps is not known.
        assert!(matches!(asked, Some(Question::Jump(jump)) if jump.doubt.is_some()));
    }
    // One yes to that clock is one for all.
    assert!(several.yes(2));
    several.run(S);
    several.are("GGG");
    // Where the new network has that time already nothing jumps, and nothing is
    // asked there. The others still are.
    let mut several = Several::giving(1, LeadConfig::default());
    several.home(worse(1), HOME - 900_000 * S);
    several.run(20 * S);
    several.ports[0].lead.foot(false, None, several.now);
    several.ports[0].lead.foot(true, None, several.now);
    several.run(10 * S);
    several.add();
    let there = Other::device(HOME - 900_000 * S);
    several.ports[1].others.push(there);
    several.run(60 * S);
    several.are("AG");
}

/// Its thread hangs in a driver: what is said of it is not what it does.
#[test]
fn a_port_that_hangs_is_said_to() {
    let mut several = Several::giving(2, LeadConfig::default());
    let still = |several: &Several| {
        let status = |port: &One| port.lead.status(several.now).stands_still_ns;
        several.ports.iter().map(status).collect::<Vec<_>>()
    };
    several.ports[1].stuck = several.now + 10 * S;
    let last = several.now + APART;
    several.run(S);
    assert_eq!(still(&several), [None, None]);
    several.run(2 * S);
    assert_eq!(still(&several), [None, Some(last)]);
    several.run(8 * S);
    assert_eq!(still(&several), [None, None]);
}

/// The question of a night: what two clocks of another rate do to its figure is
/// not another question.
#[test]
fn a_question_is_what_was_shown_until_its_figure_is_another_one() {
    let mut several = Several::giving(1, LeadConfig::default());
    several.home(worse(1), HOME - 7200 * S);
    several.word.time = Some(ClockModel {
        local_ref: several.now,
        ptp_ref: several.now + HOME - 7200 * S,
        drift: 40e-6,
    });
    several.run(20 * S);
    let mut shown = several.asked()[0].expect("asks");
    let (mut times, until) = (1, several.now + 8 * 3600 * S);
    while several.now < until {
        several.run_by(S, 100 * MS);
        several.forget();
        let asked = several.asked()[0].expect("asks");
        if !asked.is_as_shown(&shown) {
            (shown, times) = (asked, times + 1);
        }
    }
    // 1.15 s in 8 h.
    assert_eq!(times, 2);
    let jump = |ns| {
        Question::Jump(Jump {
            number: 1,
            ns,
            doubt: None,
        })
    };
    let is = |now: i64, shown: i64| jump(Some(now)).is_as_shown(&jump(Some(shown)));
    assert!(is(4 * MS, 2 * MS) && !is(5 * MS, 2 * MS));
    assert!(!is(-2 * MS, 2 * MS) && !is(5 * S, 3 * S));
    assert!(!jump(None).is_as_shown(&jump(Some(S))));
}

/// The question about home's clock that all ask, and why.
fn doubt(several: &Several) -> Option<JumpDoubt> {
    match several.one_question() {
        Question::Jump(jump) => jump.doubt,
        other => panic!("{other:?}"),
    }
}

/// The same random things as they befall one port, with the packets it sent
/// before a clock could lead several networks (966d95a9): byte for byte, where
/// nobody is to be asked. Where somebody is, a port that asked about a jump
/// that is over goes on since, and did not then.
#[test]
fn one_port_sends_what_it_did_before_there_could_be_several() {
    let mut sums = [(0, 0xcbf2_9ce4_8422_2325_u64); 2];
    let config = |ask| LeadConfig {
        unattended: true,
        comes_back: if ask {
            ComesBack::Ask
        } else {
            ComesBack::ByItself
        },
        ..LeadConfig::default()
    };
    for run in 0..60u64 {
        let (sent, hash) = &mut sums[usize::from(run % 2 == 0)];
        for (at, bytes) in random_run(run, config(run % 2 == 0)) {
            *sent += 1;
            for byte in at.to_be_bytes().into_iter().chain(bytes) {
                *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    assert_eq!(sums[0], (18_785, 13_096_787_266_384_851_021));
    assert_eq!(sums[1], (9_731, 15_096_060_365_754_278_860));
}
