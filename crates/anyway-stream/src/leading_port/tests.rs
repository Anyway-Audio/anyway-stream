// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The table of states in simulated time: one test for each of its 41 rows,
//! then what must hold whatever happens. The clock at home is a few fields
//! that a test sets; the clocks of the other network send real messages.

use super::*;
use crate::proto::ptp::{FOLLOW_UP, SYNC};

mod several;

const MS: i64 = 1_000_000;
/// PTP time less local time at home.
const HOME: i64 = 1_000_000 * S;
const ME: ClockIdentity = id(0x40);

const fn id(last: u8) -> ClockIdentity {
    ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, last])
}

fn port(last: u8) -> PortIdentity {
    PortIdentity {
        clock: id(last),
        port: 1,
    }
}

fn announce(gm: u8, priority1: u8, class: u8, accuracy: u8, steps: u16) -> Announce {
    Announce {
        origin_ns: 0,
        utc_offset: 37,
        priority1,
        clock_class: class,
        clock_accuracy: accuracy,
        variance: 0xffff,
        priority2: 128,
        grandmaster: id(gm),
        steps_removed: steps,
        time_source: 0x20,
    }
}

/// A clock in the other network.
#[derive(Clone)]
struct Other {
    from: PortIdentity,
    says: Announce,
    path: Vec<ClockIdentity>,
    domain: u8,
    ahead: i64,
    announces: bool,
    syncs: bool,
    sequence: u16,
}

impl Other {
    fn new(from: u8, says: Announce, ahead: i64) -> Other {
        Other {
            from: port(from),
            says,
            path: Vec::new(),
            domain: 110,
            ahead,
            announces: true,
            syncs: true,
            sequence: 0,
        }
    }

    /// An ordinary device, at Dante's priority1.
    fn device(ahead: i64) -> Other {
        Other::new(0x20, announce(0x20, 249, 248, 0xfe, 0), ahead)
    }

    fn better(ahead: i64) -> Other {
        Other::new(0x21, announce(0x21, 1, 6, 0x21, 0), ahead)
    }

    fn header(&self, kind: u8) -> Header {
        Header {
            message_type: kind,
            domain: self.domain,
            flags: 8,
            correction: 0,
            source: self.from,
            sequence_id: self.sequence,
            log_interval: 0,
        }
    }

    fn announcement(&self) -> Vec<u8> {
        let message = Message::Announce(self.says);
        let mut bytes = ptp::write(&self.header(ptp::ANNOUNCE), &message).unwrap();
        let path = self.path.iter().fold(Path::default(), |p, id| p.and(*id));
        if !self.path.is_empty() {
            path.append(&mut bytes);
        }
        bytes
    }
}

/// One message this port sent, at local time `at`.
#[derive(Debug, Clone)]
struct Out {
    at: i64,
    header: Header,
    message: Message,
    path: Path,
}

/// The one leading port of a clock.
fn alone(config: LeadConfig, clock: ClockIdentity, seed: u64, now: i64) -> Lead {
    let core = Arc::new(Mutex::new(Core::new(&config, clock)));
    let me = PortIdentity {
        clock,
        port: FIRST_PORT,
    };
    Lead::new(core, config, 110, 1, me, seed, now)
}

struct Sim {
    now: i64,
    lead: Lead,
    word: HomeWord,
    others: Vec<Other>,
    out: Vec<Out>,
    /// The same as octets, and when.
    raw: Vec<(i64, Vec<u8>)>,
}

fn leader(gm: u8, steps: u16) -> HomeLeader {
    HomeLeader {
        port: port(gm),
        announce: announce(gm, 128, 6, 0x21, steps),
        flags: 0x003c,
        path: Path::default(),
        sync_ns: 0,
        patience_ns: i64::MAX,
    }
}

impl Sim {
    /// The port with its cable in, home without a clock.
    fn new(config: LeadConfig) -> Sim {
        let now = 1000 * S;
        let word = HomeWord {
            number: 0,
            identity: ME,
            serving: false,
            time: None,
            drift: 0.0,
            leader: None,
            own: announce(0x40, 250, 248, 0xfe, 0),
            own_flags: 8,
            step_held: false,
            accepted: (0, 0),
            generation: 0,
            resumes: 0,
            spread_ns: 2_000,
            announced: None,
            own_ports: Vec::new(),
            circle_ns: None,
            returns: 0,
        };
        let mut lead = alone(config, ME, 7, now);
        lead.foot(true, None, now);
        Sim {
            now,
            lead,
            word,
            others: Vec::new(),
            out: Vec::new(),
            raw: Vec::new(),
        }
    }

    fn state(&self) -> LeadState {
        self.lead.state
    }

    /// Home follows `leader`, whose time is `ahead` of the local clock.
    fn home(&mut self, leader: HomeLeader, ahead: i64) {
        if self.word.time.map(|t| t.ptp_ref) != Some(ahead) && self.word.time.is_some() {
            self.word.generation += 1;
        }
        self.word.time = Some(ClockModel::fixed(0, ahead));
        self.word.leader = Some(leader);
        self.word.serving = false;
    }

    fn home_lost(&mut self) {
        self.word.time = None;
        self.word.leader = None;
    }

    fn run(&mut self, ns: i64) {
        self.run_by(ns, 10 * MS);
    }

    fn run_by(&mut self, ns: i64, step: i64) {
        let until = self.now + ns;
        while self.now < until {
            self.now += step;
            let now = self.now;
            for n in 0..self.others.len() {
                let other = &mut self.others[n];
                if now % (S / 8) >= step {
                    continue;
                }
                let whole = now % S < step;
                let mut messages = Vec::new();
                if whole && other.announces {
                    other.sequence = other.sequence.wrapping_add(1);
                    messages.push(other.announcement());
                }
                if other.syncs {
                    let origin_ns = now + other.ahead - 30_000;
                    let sync = Message::Sync { origin_ns };
                    messages.push(ptp::write(&other.header(SYNC), &sync).unwrap());
                }
                for message in messages {
                    self.lead.hear(&message, now, None);
                }
            }
            self.lead.tick(self.word.clone(), now);
            for transmit in self.lead.poll(now) {
                let follow_up = match transmit.report {
                    Some(Sent::Sync(sequence)) => self.lead.sent(sequence, now),
                    _ => None,
                };
                for bytes in [Some(transmit.bytes), follow_up].into_iter().flatten() {
                    // Its own Announce comes back to it.
                    self.lead.hear(&bytes, now, None);
                    self.keep(&bytes);
                }
            }
        }
    }

    /// Keeps a message, and holds it to what may be sent at all.
    fn keep(&mut self, bytes: &[u8]) {
        self.raw.push((self.now, bytes.to_vec()));
        let state = self.lead.state;
        assert!(
            matches!(state, LeadState::Giving | LeadState::Holding),
            "sent while {state:?}"
        );
        let (header, message) = ptp::parse(bytes).unwrap();
        assert_eq!(header.source, PortIdentity { clock: ME, port: 2 });
        if let Message::Announce(says) = &message {
            if state == LeadState::Holding {
                assert_eq!(says.grandmaster, ME, "held time under another's name");
                assert_eq!((says.steps_removed, says.clock_accuracy), (0, 0xfe));
                assert_eq!(header.flags & !FLAG_PTP_TIMESCALE, 0);
            }
        }
        self.out.push(Out {
            at: self.now,
            path: Path::of(bytes).unwrap(),
            header,
            message,
        });
    }

    /// The port in `state`, for a second or more, with home as good as it can
    /// be there.
    fn in_state(state: LeadState) -> Sim {
        let mut sim = Sim::new(LeadConfig::default());
        match state {
            LeadState::Off => {
                sim.home(leader(1, 0), HOME);
                sim.lead.end(sim.now);
                sim.run(S);
            }
            LeadState::Looking => {
                sim.home(leader(1, 0), HOME);
                sim.run(20 * S);
                sim.lead.foot(false, None, sim.now);
                sim.lead.foot(true, None, sim.now);
                sim.run(S);
            }
            LeadState::Waiting => {
                sim.run(4 * S);
                sim.home(leader(1, 0), HOME);
                sim.run(4 * S);
            }
            LeadState::Giving => {
                sim.home(leader(1, 0), HOME);
                sim.run(20 * S);
            }
            LeadState::Holding => {
                sim = Sim::in_state(LeadState::Giving);
                sim.home_lost();
                sim.run(S);
            }
            LeadState::Quiet => {
                sim = Sim::in_state(LeadState::Giving);
                sim.others.push(Other::better(HOME));
                sim.run(5 * S);
            }
            LeadState::Asking => {
                sim.home(leader(1, 0), HOME);
                sim.others.push(Other::better(HOME));
                sim.run(20 * S);
            }
        }
        assert_eq!(sim.state(), state, "{:?}", sim.lead.why);
        sim.out.clear();
        sim
    }

    fn announces(&self) -> Vec<(i64, Announce, u16)> {
        let one = |out: &Out| match out.message {
            Message::Announce(says) => Some((out.at, says, out.header.flags)),
            _ => None,
        };
        self.out.iter().filter_map(one).collect()
    }

    /// The times given, less the local clock.
    fn given(&self) -> Vec<(i64, i64)> {
        let one = |out: &Out| match out.message {
            Message::FollowUp { precise_origin_ns } => Some((out.at, precise_origin_ns - out.at)),
            _ => None,
        };
        self.out.iter().filter_map(one).collect()
    }

    fn last_name(&self) -> ClockIdentity {
        self.announces().last().expect("announces").1.grandmaster
    }

    fn why(&self) -> LeadWhy {
        self.lead.why
    }

    /// Says yes to what is asked, as it is shown now.
    fn press(&mut self) {
        let asked = self.lead.asks.expect("asks");
        assert!(self.lead.answer(Answer::Yes(asked), self.now));
    }

    /// Home's person lets the step go that is held back, `by` that much.
    fn accept_step(&mut self, by: i64, ahead: i64) {
        self.word.step_held = false;
        self.word.accepted = (self.word.accepted.0 + 1, by);
        self.home(leader(1, 0), ahead);
    }

    fn asks_first(&mut self) {
        lock(&self.lead.core).comes_back = ComesBack::Ask;
    }

    /// The jump a person is asked about, if that is what is asked.
    fn asked_jump(&self) -> Option<Option<i64>> {
        match self.lead.asks {
            Some(Question::Jump(jump)) => Some(jump.ns),
            _ => None,
        }
    }

    fn cable_blinks(&mut self) {
        self.lead.foot(false, None, self.now);
        self.run(300 * MS);
        self.lead.foot(true, None, self.now);
    }

    /// The first time given that is not `HOME`, and when.
    fn first_other_time(&self) -> Option<(i64, i64)> {
        self.given().into_iter().find(|(_, ahead)| *ahead != HOME)
    }

    fn yes(&mut self) {
        let answer = self.lead.asks.map_or(Answer::Join, Answer::Yes);
        self.lead.answer(answer, self.now);
    }
}

const STATES: [LeadState; 7] = [
    LeadState::Off,
    LeadState::Looking,
    LeadState::Waiting,
    LeadState::Giving,
    LeadState::Holding,
    LeadState::Quiet,
    LeadState::Asking,
];

fn letter(state: LeadState) -> char {
    "OLWGHQA".chars().nth(state as usize).unwrap()
}

/// Lets `happen` befall a port in each state, runs `ns` more, and compares
/// the states then with `want`: a letter for each of "OLWGHQA", `-` for a
/// state in which it cannot happen.
fn row(want: &str, ns: i64, happen: impl Fn(&mut Sim)) {
    let mut got = String::new();
    for (state, wanted) in STATES.into_iter().zip(want.chars()) {
        if wanted == '-' {
            got.push('-');
            continue;
        }
        let mut sim = Sim::in_state(state);
        happen(&mut sim);
        sim.run(ns);
        got.push(letter(sim.state()));
    }
    assert_eq!(got, want, "from OLWGHQA");
}

// -------------------------------------------------------------- home, h1-h15

#[test]
fn h1_home_is_locked() {
    row("OLWGGQA", S, |sim| sim.home(leader(1, 0), HOME));
    // The first lock has to stand for 16 s; not one packet before.
    let mut sim = Sim::new(LeadConfig::default());
    sim.run(10 * S);
    sim.home(leader(1, 0), HOME);
    sim.run(16 * S - 20 * MS);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Waiting, 0));
    sim.run(40 * MS);
    assert_eq!(sim.state(), LeadState::Giving);
    let (_, says, flags) = sim.announces()[0];
    assert_eq!((says.grandmaster, says.steps_removed), (id(1), 1));
    // Home's 100 ns become "within 1 ms": the port's own part.
    assert_eq!((says.clock_accuracy, says.clock_class), (WITHIN_1_MS, 6));
    assert_eq!(
        (says.utc_offset, flags, says.time_source),
        (37, 0x003c, 0x20)
    );
    assert!(sim.given().iter().all(|(_, ahead)| *ahead == HOME));
    // The same where a clock there has the same time already.
    let mut sim = Sim::new(LeadConfig::default());
    sim.others = vec![Other::device(HOME)];
    sim.run(10 * S);
    sim.home(leader(1, 0), HOME);
    sim.run(16 * S - 20 * MS);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Waiting, 0));
    sim.run(40 * MS);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn h2_home_is_locked_and_the_other_networks_time_is_far_off() {
    let far = |sim: &mut Sim| {
        sim.others.push(Other::device(HOME + 3 * S));
        sim.run(3 * S);
    };
    // By itself: W and H only after 16 s.
    let mut waits = Sim::in_state(LeadState::Waiting);
    far(&mut waits);
    assert_eq!(waits.state(), LeadState::Waiting);
    waits.run(20 * S);
    assert_eq!(waits.state(), LeadState::Giving);
    let mut holds = Sim::in_state(LeadState::Holding);
    holds.home(leader(1, 0), HOME + 5 * S);
    holds.run(15 * S);
    assert_eq!(holds.why(), LeadWhy::HomeJumped(5 * S));
    assert!(holds.given().iter().all(|(_, ahead)| *ahead == HOME));
    holds.run(2 * S);
    assert_eq!(holds.state(), LeadState::Giving);
    row("OL---QA", S, |sim| sim.home(leader(1, 0), HOME + 5 * S));
    // Asking first, for a join made before.
    let mut config = LeadConfig {
        comes_back: ComesBack::Ask,
        ..LeadConfig::default()
    };
    config.seen = Some(BothSeen::default());
    let mut asks = Sim::new(config);
    asks.home(leader(1, 0), HOME);
    far(&mut asks);
    asks.run(20 * S);
    let ns = asks.asked_jump().expect("asks").expect("a figure");
    assert!((ns + 3 * S).abs() < MS, "{ns}");
    assert_eq!((asks.state(), asks.out.len()), (LeadState::Asking, 0));
}

#[test]
fn h3_home_is_unlocked_for_a_moment() {
    row("OLWGHQA", 3 * S, |sim| sim.word.time = None);
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.word.time = None;
    sim.run(3 * S);
    // The last name and the last line, and no Announce missing.
    let says = sim.announces();
    assert_eq!(says.len(), 3);
    assert!(says
        .iter()
        .all(|(_, a, _)| (a.grandmaster, a.steps_removed) == (id(1), 1)));
    assert!(sim.given().iter().all(|(_, ahead)| *ahead == HOME));
}

#[test]
fn h4_homes_leader_is_lost() {
    row("OLWHHQA", S, |sim| sim.home_lost());
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.home_lost();
    sim.run(20 * MS);
    // At once, in its own name, with the time it had.
    let (_, says, flags) = sim.announces()[0];
    assert_eq!(
        (says.grandmaster, says.priority1, says.clock_class),
        (ME, 250, 248)
    );
    assert_eq!((flags, says.utc_offset, says.time_source), (8, 37, 0xa0));
    assert_eq!(sim.why(), LeadWhy::HomeLost);
    // Its leader still heard: after 4 s.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.word.time = None;
    sim.run(4 * S - 20 * MS);
    assert_eq!(sim.state(), LeadState::Giving);
    sim.run(40 * MS);
    assert_eq!(sim.state(), LeadState::Holding);
    // Home goes over to another grandmaster 7 s after the last Sync, and has
    // no time of it for 1 s, or for longer: the name before is good for 10 s.
    for (long, held) in [(S, false), (4 * S, true)] {
        let mut sim = Sim::in_state(LeadState::Giving);
        let last = sim.now;
        let leader_1 = sim.word.leader.as_mut().unwrap();
        (leader_1.sync_ns, leader_1.patience_ns) = (last, STANDBY_NS);
        sim.run(7 * S);
        sim.word.time = None;
        sim.word.leader = Some(leader(2, 0));
        sim.run(long);
        let says = sim.announces();
        assert_eq!(says.iter().any(|(_, a, _)| a.grandmaster == ME), held);
        let named = says.iter().rfind(|(_, a, _)| a.grandmaster == id(1));
        assert!(named.unwrap().0 - last <= 10 * S);
        sim.home(leader(2, 0), HOME);
        sim.run(20 * MS);
        assert_eq!((sim.state(), sim.last_name()), (LeadState::Giving, id(2)));
    }
    // The held time runs on at home's rate, not at that of a slew.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.word.drift = 5e-6;
    sim.word.time = Some(ClockModel {
        local_ref: sim.now,
        ptp_ref: sim.now + HOME,
        drift: 105e-6,
    });
    sim.run(S);
    let before = sim.given().last().unwrap().1;
    sim.home_lost();
    sim.run(10 * S);
    let grown = sim.given().last().unwrap().1 - before;
    assert!((grown - 50_000).abs() < 15_000, "{grown}");
}

#[test]
fn h5_home_slews() {
    row("OLWGGQA", S, |sim| sim.home(leader(1, 0), HOME + 900_000));
    let mut sim = Sim::in_state(LeadState::Giving);
    for n in 0..1000 {
        sim.word.time = Some(ClockModel::fixed(0, HOME + n * 1000));
        sim.run(10 * MS);
        let given = sim.given();
        if let Some((at, ahead)) = given.last().filter(|(at, _)| *at == sim.now) {
            assert_eq!(*ahead, HOME + n * 1000, "at {at}");
        }
    }
    assert!(sim
        .announces()
        .iter()
        .all(|(_, a, _)| a.grandmaster == id(1)));
}

#[test]
fn h6_home_steps() {
    row("OLWHHQA", S, |sim| sim.home(leader(1, 0), HOME + 3 * S));
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.home(leader(1, 0), HOME + 3 * S);
    let from = sim.now;
    sim.run(18 * S);
    // The old time in its own name for 16 s, then one step.
    let given = sim.given();
    let steps: Vec<_> = given.windows(2).filter(|w| w[0].1 != w[1].1).collect();
    assert_eq!(steps.len(), 1);
    let after = steps[0][1].0 - from;
    assert!((16 * S..17 * S).contains(&after), "{after}");
    assert_eq!(sim.state(), LeadState::Giving);
    for (at, says, _) in sim.announces() {
        let homes = at - from >= after;
        assert_eq!(says.grandmaster == id(1), homes, "at {}", at - from);
    }
    // A false lock, taken back within 5 s, never reaches the other network.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.home(leader(1, 0), HOME + 3 * S);
    sim.run(5 * S);
    sim.home(leader(1, 0), HOME);
    sim.run(20 * S);
    assert!(sim.given().iter().all(|(_, ahead)| *ahead == HOME));
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn h6_home_steps_and_a_person_is_asked() {
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.asks_first();
    sim.home(leader(1, 0), HOME + 3 * S);
    sim.run(60 * S);
    assert_eq!(sim.state(), LeadState::Holding);
    assert_eq!(sim.asked_jump(), Some(Some(3 * S)));
    assert!(sim.given().iter().all(|(_, ahead)| *ahead == HOME));
    // It grows: up to 1 ms it is the same, then another one with its figure,
    // and a yes to the one shown before does not count.
    let shown = sim.lead.asks.unwrap();
    sim.home(leader(1, 0), HOME + 3 * S + 900_000);
    sim.run(20 * S);
    assert_eq!(sim.lead.asks, Some(shown));
    sim.home(leader(1, 0), HOME + 500 * S);
    sim.run(20 * S);
    assert_eq!(sim.asked_jump(), Some(Some(500 * S)));
    assert!(!sim.lead.answer(Answer::Yes(shown), sim.now));
    // Nor one while home has no time.
    let shown = sim.lead.asks.unwrap();
    let mut lost = Sim::in_state(LeadState::Quiet);
    lost.asks_first();
    lost.others[0].ahead = HOME - 3 * S;
    lost.run(3 * S);
    lost.others.clear();
    lost.run(10 * S);
    let asked = lost.lead.asks.expect("asks");
    lost.home_lost();
    lost.run(S);
    assert!(!lost.lead.answer(Answer::Yes(asked), lost.now));
    sim.run(S);
    assert_eq!(sim.state(), LeadState::Holding);
    assert!(sim.lead.answer(Answer::Yes(shown), sim.now));
    sim.run(20 * MS);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn h7_home_holds_back_a_step() {
    row("OLWHHQA", S, |sim| sim.word.step_held = true);
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.word.step_held = true;
    sim.run(30 * S);
    assert_eq!(sim.why(), LeadWhy::StepHeld);
    assert!(sim.announces().iter().all(|(_, a, _)| a.grandmaster == ME));
    assert!(sim.given().iter().all(|(_, ahead)| *ahead == HOME));
}

#[test]
fn h8_the_step_held_back_is_accepted() {
    // Also where jumps are asked about: the person has answered.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.asks_first();
    sim.word.step_held = true;
    sim.run(5 * S);
    sim.accept_step(3 * S, HOME + 3 * S);
    sim.run(15 * S);
    assert_eq!((sim.state(), sim.lead.asks), (LeadState::Holding, None));
    sim.run(2 * S);
    assert_eq!((sim.state(), sim.last_name()), (LeadState::Giving, id(1)));
    // But not when a jump waited already: theirs was the held step only.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.asks_first();
    sim.home(leader(1, 0), HOME + 3 * S);
    sim.run(20 * S);
    sim.word.step_held = true;
    sim.run(5 * S);
    sim.accept_step(5 * S, HOME + 8 * S);
    sim.run(20 * S);
    assert_eq!(sim.first_other_time(), None);
    assert_eq!(sim.asked_jump(), Some(Some(8 * S)));
    row("OL---QA", S, |sim| {
        sim.word.step_held = true;
        sim.run(S);
        sim.accept_step(3 * S, HOME + 3 * S);
    });
}

#[test]
fn h9_another_grandmaster_carries_homes_time_on() {
    row("OLWGGQA", S, |sim| sim.home(leader(2, 0), HOME + 5_000));
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.home(leader(2, 3), HOME + 5_000);
    sim.run(20 * MS);
    // Its name at once, before any Sync.
    assert!(matches!(sim.out[0].message, Message::Announce(_)));
    let (_, says, _) = sim.announces()[0];
    assert_eq!((says.grandmaster, says.steps_removed), (id(2), 4));
}

#[test]
fn h10_another_grandmaster_has_another_time() {
    row("OLWHHQA", S, |sim| sim.home(leader(2, 0), HOME + 3 * S));
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.home(leader(2, 0), HOME + 3 * S);
    sim.run(17 * S);
    assert_eq!((sim.state(), sim.last_name()), (LeadState::Giving, id(2)));
    // Never the new name with the old time, nor the old name with the new.
    let mut name = ME;
    for out in &sim.out {
        match out.message {
            Message::Announce(says) => name = says.grandmaster,
            Message::FollowUp { precise_origin_ns } => {
                let ahead = precise_origin_ns - out.at;
                let want = if ahead == HOME { ME } else { id(2) };
                assert_eq!(name, want);
            }
            _ => {}
        }
    }
}

#[test]
fn h11_the_grandmaster_says_something_else_of_its_time() {
    let class = |class| {
        move |sim: &mut Sim| {
            let mut leader = leader(1, 0);
            leader.announce.clock_class = class;
            leader.flags = 0x000c;
            sim.home(leader, HOME);
        }
    };
    row("OLWGGQA", S, class(248));
    let mut sim = Sim::in_state(LeadState::Giving);
    for wanted in [7, 248] {
        class(wanted)(&mut sim);
        sim.run(S);
        let (_, says, flags) = *sim.announces().last().unwrap();
        assert_eq!((says.clock_class, flags), (wanted, 0x000c));
    }
}

#[test]
fn h12_this_computers_own_clock_leads_home() {
    let own = |sim: &mut Sim| {
        sim.word.serving = true;
        sim.word.leader = None;
        sim.word.time = Some(ClockModel::fixed(0, HOME));
    };
    row("OLGGGQA", S, own);
    let mut sim = Sim::in_state(LeadState::Giving);
    own(&mut sim);
    sim.run(S);
    let (_, says, _) = *sim.announces().last().unwrap();
    assert_eq!((says.grandmaster, says.steps_removed), (ME, 0));
    assert_eq!(says.clock_accuracy, 0xfe);
    assert_eq!(sim.out.last().map(|_| sim.why()), Some(LeadWhy::OwnTime));
    let traced = sim.out.iter().rfind(|out| out.path != Path::default());
    assert_eq!(traced.unwrap().path.clocks(), [ME]);
}

#[test]
fn h13_home_is_not_recognised() {
    // Its cable was out, and the clock there now is none that was known.
    let elsewhere = |sim: &mut Sim| {
        sim.word.returns += 1;
        sim.home(leader(9, 0), HOME);
    };
    row("OLWHHQA", S, elsewhere);
    row("O-AHH--", 61 * S, elsewhere);
    for state in [LeadState::Giving, LeadState::Holding] {
        let mut sim = Sim::in_state(state);
        elsewhere(&mut sim);
        sim.run(61 * S);
        assert_eq!(sim.why(), LeadWhy::HomeNotKnown);
        assert_eq!(sim.lead.asks, Some(Question::HomeNotKnown));
        sim.yes();
        sim.run(S);
        assert_eq!((sim.state(), sim.last_name()), (LeadState::Giving, id(9)));
    }
    // Its cable out and in again in the same network: nothing is asked.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.word.returns += 1;
    sim.run(S);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn h14_the_time_runs_in_a_circle() {
    let offered = |sim: &mut Sim| sim.word.circle_ns = Some(sim.now);
    row("OLWHHQA", S, offered);
    let rises = |sim: &mut Sim| {
        for steps in [0, 1, 2] {
            sim.home(leader(1, steps), HOME);
            sim.run(S);
        }
    };
    let far = |sim: &mut Sim| {
        sim.home(leader(1, 7), HOME);
        sim.run(S);
    };
    for (circle, still) in [(&rises as &dyn Fn(&mut Sim), false), (&far, true)] {
        let mut sim = Sim::in_state(LeadState::Giving);
        circle(&mut sim);
        sim.run(S);
        assert_eq!(sim.why(), LeadWhy::Circle);
        // Back 10 s after the last sign.
        sim.run(7 * S);
        assert_eq!(sim.why(), LeadWhy::Circle);
        sim.run(4 * S);
        assert_eq!(sim.state() == LeadState::Holding, still);
    }
    // An honest step more, and one less, are none.
    let mut sim = Sim::in_state(LeadState::Giving);
    for steps in [0, 1, 0, 1, 1, 6, 5] {
        if steps == 6 {
            sim.run(4 * S);
            sim.home(leader(2, 6), HOME);
        } else if steps == 5 {
            sim.home(leader(2, 5), HOME);
        } else {
            sim.home(leader(1, steps), HOME);
        }
        sim.run(S);
        assert_eq!(sim.state(), LeadState::Giving, "{steps}");
    }
}

#[test]
fn h15_homes_time_arrives_badly() {
    row("O--G-QA", 12 * S, |sim| sim.word.spread_ns = 5 * MS);
    let mut waits = Sim::new(LeadConfig::default());
    waits.home(leader(1, 0), HOME);
    waits.word.spread_ns = 5 * MS;
    waits.run(12 * S);
    assert_eq!(waits.state(), LeadState::Waiting);
    // A bad time from home is still home's.
    waits.run(5 * S);
    assert_eq!(waits.state(), LeadState::Giving);
    assert_eq!(waits.announces()[0].1.clock_accuracy, 0x2b);
}

#[test]
fn h15_the_accuracy_is_a_class_that_does_not_flutter() {
    let mut sim = Sim::in_state(LeadState::Giving);
    let says = |sim: &Sim| sim.announces().last().unwrap().1.clock_accuracy;
    sim.word.spread_ns = 5 * MS;
    sim.run(9 * S);
    assert_eq!(says(&sim), 0x29);
    sim.word.spread_ns = 2_000;
    sim.run(S);
    sim.word.spread_ns = 5 * MS;
    sim.run(12 * S);
    assert_eq!(says(&sim), 0x2b);
    sim.word.spread_ns = 50 * MS;
    sim.run(12 * S);
    assert_eq!(says(&sim), 0xfe);
    // Better only after 10 minutes under half of the limit.
    sim.word.spread_ns = 700_000;
    sim.run(595 * S);
    assert_eq!(says(&sim), 0xfe);
    sim.run(10 * S);
    assert_eq!(says(&sim), 0x2b);
    sim.run(700 * S);
    assert_eq!(says(&sim), 0x2b);
    sim.word.spread_ns = 400_000;
    sim.run(602 * S);
    assert_eq!(says(&sim), 0x29);
    assert_eq!(sim.state(), LeadState::Giving);
}

// ------------------------------------------------- the other network, b1-b14

/// As [`row`], with only `clocks` in the other network; the look is over in
/// the second column, and home could be given at once.
fn heard(want: &str, ns: i64, clocks: impl Fn() -> Vec<Other>) {
    row(want, ns, |sim| sim.others = clocks());
}

#[test]
fn b1_no_clock_is_there() {
    // A look that ends with home's time at hand goes straight on to giving.
    heard("OGWGH-A", 6 * S, Vec::new);
    // What was quiet for the clock begins when that is gone (b9).
    heard("-----G-", 9 * S, Vec::new);
    // Without one it waits.
    let mut sim = Sim::new(LeadConfig::default());
    sim.run(7 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Waiting, 0));
}

#[test]
fn b2_a_worse_clock_is_there() {
    let device = || vec![Other::device(HOME)];
    heard("OGWG-", 6 * S, device);
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = device();
    sim.run(100 * S);
    assert_eq!((sim.state(), sim.last_name()), (LeadState::Giving, id(1)));
    // The clock it is quiet for says once that it is worse: a stray one. Then
    // it does twice in a row.
    let mut sim = Sim::in_state(LeadState::Quiet);
    let better = sim.others[0].says;
    sim.others[0].says.priority1 = 249;
    sim.run(S);
    sim.others[0].says = better;
    sim.run(3 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Quiet, 0));
    sim.others[0].says.priority1 = 249;
    sim.run(2 * S);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn b3_a_worse_clock_does_not_give_way() {
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = vec![Other::device(HOME)];
    sim.run(9 * S);
    assert_eq!(sim.lead.status(sim.now).also_gives, None);
    sim.run(2 * S);
    assert_eq!(sim.lead.status(sim.now).also_gives, Some(port(0x20)));
    assert_eq!(sim.state(), LeadState::Giving);
    let mut sim = Sim::in_state(LeadState::Holding);
    // Worse than its own name.
    sim.others = vec![Other::new(0x22, announce(0x22, 251, 248, 0xfe, 0), HOME)];
    sim.run(11 * S);
    assert_eq!(sim.lead.status(sim.now).also_gives, Some(port(0x22)));
    assert_eq!(sim.state(), LeadState::Holding);
}

#[test]
fn b4_the_same_grandmaster_comes_by_another_way() {
    // As far from it as this port, and by a higher and a lower identity.
    let by = |from| {
        let mut says = announce(1, 128, 6, 0x29, 1);
        says.time_source = 0x20;
        move || vec![Other::new(from, says, HOME)]
    };
    heard("OQQGQQQ", 6 * S, by(0x50));
    heard("OQQQQQQ", 6 * S, by(0x30));
    let mut sim = Sim::in_state(LeadState::Holding);
    sim.others = by(0x50)();
    sim.run(4 * S);
    assert_eq!(sim.why(), LeadWhy::SameClock(port(0x50)));
}

/// Two computers join the same two networks at one moment: one of them gives
/// the time after a few seconds, whichever they are.
#[test]
fn b4_two_that_begin_together_part() {
    for n in 0..50u64 {
        let start = 1000 * S;
        // The second is up to 100 ms behind.
        let late = [0, (n % 11) as i64 * 10 * MS];
        let mut leads = [id(0x40), id(0x41)].map(|me| alone(LeadConfig::default(), me, n, start));
        let mut word = Sim::new(LeadConfig::default());
        word.home(leader(1, 0), HOME);
        let mut both = 0;
        for step in 0..3000i64 {
            let now = start + step * 10 * MS;
            for which in 0..2 {
                if now < start + late[which] {
                    continue;
                }
                let lead = &mut leads[which];
                lead.foot(true, None, now);
                let mut home = word.word.clone();
                home.identity = lead.me.clock;
                lead.tick(home, now);
                let mut sent = Vec::new();
                for transmit in lead.poll(now) {
                    let follow_up = match transmit.report {
                        Some(Sent::Sync(sequence)) => lead.sent(sequence, now),
                        _ => None,
                    };
                    sent.push(transmit.bytes);
                    sent.extend(follow_up);
                }
                for bytes in sent {
                    leads[1 - which].hear(&bytes, now + 30_000, None);
                }
            }
            both += i64::from(leads.iter().all(Lead::sends));
        }
        let states = leads.each_ref().map(|lead| lead.state);
        assert_eq!(states, [LeadState::Giving, LeadState::Quiet], "{n}");
        assert!(both <= 300, "both for {both} times 10 ms");
    }
}

#[test]
fn b5_another_is_nearer_to_the_same_grandmaster() {
    let site = || vec![Other::new(0x50, announce(1, 128, 6, 0x21, 0), HOME)];
    heard("OQQQQQQ", 6 * S, site);
}

#[test]
fn b6_a_better_clock_gives_time() {
    let better = || vec![Other::better(HOME + 5 * S)];
    // The first look asks; one for a cable, a restart or a sleep does not.
    heard("OQQQQQA", 6 * S, better);
    let mut first = Sim::new(LeadConfig::default());
    first.home(leader(1, 0), HOME);
    first.others = better();
    first.run(8 * S);
    assert_eq!(first.lead.asks, Some(Question::HomeWouldLose(port(0x21))));
    // Home had no time yet when the look ended: asked when it can be compared.
    let mut late = Sim::new(LeadConfig::default());
    late.others = better();
    late.run(10 * S);
    assert_eq!(late.state(), LeadState::Waiting);
    late.home(leader(1, 0), HOME);
    late.run(3 * S);
    assert_eq!(late.lead.asks, Some(Question::HomeWouldLose(port(0x21))));
    // Joined all the same, it is quiet.
    late.yes();
    late.run(10 * S);
    assert_eq!(late.why(), LeadWhy::BetterClock(port(0x21)));
    // Quiet within two Announces.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = better();
    let from = sim.now;
    sim.run(10 * S);
    assert!(sim.out.last().unwrap().at - from <= 2 * S);
}

#[test]
fn b6_two_equal_clocks_and_the_one_passed_on_loses() {
    let mut sim = Sim::new(LeadConfig::default());
    sim.home(leader(1, 0), HOME);
    sim.others = vec![Other::new(0x60, announce(0x60, 128, 6, 0x21, 0), HOME)];
    sim.run(20 * S);
    assert_eq!(sim.lead.asks, Some(Question::HomeWouldLose(port(0x60))));
}

#[test]
fn b7_a_claim_without_syncs_is_said_and_not_obeyed() {
    let claim = || {
        let mut other = Other::better(HOME);
        other.syncs = false;
        vec![other]
    };
    heard("OGWGH-A", 6 * S, claim);
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = claim();
    sim.run(60 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    assert_eq!(sim.announces().len(), 60);
    assert_eq!(sim.lead.status(sim.now).claims, Some(port(0x21)));
}

#[test]
fn b8_homes_grandmasters_name_with_another_time() {
    let lies = |from| move || vec![Other::new(from, announce(1, 128, 6, 0x21, 5), HOME + S)];
    heard("OQQQQQ-", 6 * S, lies(0x50));
    // Also one that would lose by its steps.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = lies(0x50)();
    sim.run(4 * S);
    assert_eq!(sim.why(), LeadWhy::FalseName(port(0x50)));
}

#[test]
fn b9_the_clock_it_was_quiet_for_is_gone() {
    for (far, asks) in [(0, false), (3 * S, false), (3 * S, true)] {
        let mut sim = Sim::in_state(LeadState::Quiet);
        if asks {
            sim.asks_first();
        }
        sim.others[0].ahead = HOME + far;
        sim.run(5 * S);
        sim.others.clear();
        sim.run(5 * S);
        assert_eq!((sim.state(), sim.out.len()), (LeadState::Quiet, 0));
        sim.run(3 * S);
        if asks {
            // The jump against the clock the network followed.
            let ns = sim.asked_jump().expect("asks").expect("a figure");
            assert!((ns + far).abs() < MS, "{ns}");
        } else {
            assert_eq!(sim.state(), LeadState::Giving);
        }
    }
    // Home lost meanwhile: it has no time to give, and does not begin.
    let mut sim = Sim::in_state(LeadState::Quiet);
    sim.home_lost();
    sim.run(5 * S);
    assert_eq!(sim.state(), LeadState::Quiet);
    sim.others.clear();
    sim.run(30 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Waiting, 0));
}

#[test]
fn b10_both_cables_are_in_one_network() {
    // Three ways to tell: its Announce heard at home, home's heard here, and
    // home's leader heard here by the very same port.
    let at_home = |sim: &mut Sim| sim.word.own_ports = vec![(2, sim.now)];
    row("OOOOOOO", S, at_home);
    let leaders_port = || vec![Other::new(1, announce(1, 128, 6, 0x21, 0), HOME)];
    heard("OOOOQOO", 7 * S, leaders_port);
    let mut sim = Sim::in_state(LeadState::Giving);
    let mut own = Other::new(0x40, sim.word.own, HOME);
    let bytes = own.announcement();
    sim.word.announced = Some((own.sequence, announce_hash(&bytes)));
    sim.run(S);
    sim.lead.hear(&bytes, sim.now, None);
    sim.run(20 * MS);
    assert_eq!(
        (sim.state(), sim.why()),
        (LeadState::Off, LeadWhy::OneNetwork)
    );
    own.sequence += 1;
    // Apart again, a new look, and it goes on.
    sim.out.clear();
    sim.run(9 * S);
    assert_eq!(sim.state(), LeadState::Off);
    sim.run(6 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Looking, 0));
    sim.run(3 * S);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn b11_another_uses_its_name() {
    let twin = |sim: &mut Sim| {
        for sequence in [900, 901] {
            let mut other = Other::new(0x40, announce(0x40, 250, 248, 0xfe, 0), HOME);
            other.from.port = 2;
            other.sequence = sequence;
            sim.lead.hear(&other.announcement(), sim.now, None);
            sim.run(20 * MS);
        }
    };
    row("OAAAAAA", 20 * MS, twin);
    let mut sim = Sim::in_state(LeadState::Giving);
    twin(&mut sim);
    assert_eq!(sim.lead.asks, Some(Question::NameTaken));
    assert_eq!(sim.lead.me.clock, ME);
    sim.out.clear();
    sim.run(30 * S);
    assert_eq!(sim.out.len(), 0);
    sim.yes();
    sim.run(8 * S);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn b12_its_own_time_comes_back() {
    let by_path = || {
        let mut other = Other::new(0x50, announce(1, 128, 6, 0x21, 0), HOME);
        other.path = vec![id(1), ME, id(0x50)];
        other
    };
    let by_name = || Other::new(0x51, announce(0x40, 1, 6, 0x21, 3), HOME + S);
    row("OGWGH-A", 6 * S, |sim| {
        sim.others = vec![by_path(), by_name()]
    });
}

#[test]
fn b13_a_worse_clock_passes_time_on() {
    let switch = || vec![Other::new(0x50, announce(0x51, 249, 248, 0xfe, 1), HOME)];
    heard("OAWGQ-A", 6 * S, switch);
    let mut sim = Sim::new(LeadConfig::default());
    sim.home(leader(1, 0), HOME);
    sim.others = switch();
    sim.run(8 * S);
    assert_eq!(sim.lead.asks, Some(Question::PassesTimeOn(port(0x50))));
    // Told once, it is not asked again, not after the next cable either.
    sim.yes();
    sim.run(30 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    sim.lead.foot(false, None, sim.now);
    sim.lead.foot(true, None, sim.now);
    sim.run(8 * S);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn b14_clocks_in_another_domain_only() {
    let elsewhere = || {
        let mut other = Other::better(HOME);
        other.domain = 111;
        vec![other]
    };
    heard("OOWGH-A", 6 * S, elsewhere);
    let mut sim = Sim::new(LeadConfig::default());
    sim.others = elsewhere();
    sim.run(8 * S);
    assert_eq!(sim.why(), LeadWhy::OtherDomain(111));
}

// --------------------------------- the cable, the computer, the person, c m

#[test]
fn c1_the_cable_is_out() {
    row("OLLLLLL", S, |sim| sim.lead.foot(false, None, sim.now));
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.lead.foot(false, None, sim.now);
    sim.run(100 * S);
    assert_eq!((sim.out.len(), sim.why()), (0, LeadWhy::NoCable));
}

/// The cable out for `away`, and in again: a full look, whatever the state
/// was, and then on by itself. Gives the port after that.
fn cable_back(away: i64, meanwhile: Option<Other>) -> Sim {
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = vec![Other::device(HOME)];
    sim.run(5 * S);
    sim.lead.foot(false, None, sim.now);
    sim.out.clear();
    sim.run(away);
    sim.others = meanwhile.into_iter().collect();
    sim.lead.foot(true, None, sim.now);
    sim.run(6 * S - 10 * MS);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Looking, 0));
    sim.run(100 * MS);
    sim
}

#[test]
fn c2_the_cable_is_in_again_after_5_s() {
    let sim = cable_back(5 * S, Some(Other::device(HOME + 500_000)));
    assert_eq!(sim.state(), LeadState::Giving);
    row("OLLLLLL", S, |sim| {
        sim.lead.foot(false, None, sim.now);
        sim.lead.foot(true, None, sim.now);
    });
}

#[test]
fn c3_the_cable_is_in_again_after_a_minute() {
    // Another clock has taken the lead meanwhile, and is the better one.
    let mut sim = cable_back(60 * S, Some(Other::better(HOME)));
    // Nobody it knew is there: it is not sure of the network.
    assert_eq!(sim.state(), LeadState::Looking);
    sim.others.push(Other::device(HOME));
    sim.run(3 * S);
    assert_eq!(sim.state(), LeadState::Quiet);
}

#[test]
fn c4_the_cable_is_in_again_after_ten_minutes() {
    let sim = cable_back(600 * S, Some(Other::device(HOME + 36 * MS)));
    // The jump follows the join's choice: by itself.
    assert_eq!(sim.state(), LeadState::Giving);
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.asks_first();
    sim.others = vec![Other::device(HOME)];
    sim.run(5 * S);
    sim.lead.foot(false, None, sim.now);
    sim.run(600 * S);
    sim.others = vec![Other::device(HOME + 36 * MS)];
    sim.lead.foot(true, None, sim.now);
    sim.run(7 * S);
    let ns = sim.asked_jump().expect("asks").expect("a figure");
    assert!((ns + 36 * MS).abs() < MS);
    sim.press();
    sim.run(20 * MS);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn c5_the_other_network_is_not_recognised() {
    // The same subnet, other devices: not one Announce, and a question.
    let mut sim = cable_back(
        5 * S,
        Some(Other::new(0x77, announce(0x77, 250, 248, 0xfe, 0), 0)),
    );
    sim.run(53 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Looking, 0));
    sim.run(2 * S);
    assert_eq!(sim.lead.asks, Some(Question::OtherNotKnown));
    sim.yes();
    sim.run(5 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Looking, 0));
    sim.run(2 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    // The host knows better, by the devices' names.
    let mut sim = cable_back(5 * S, None);
    assert_eq!(sim.state(), LeadState::Looking);
    sim.lead.recognised(false);
    sim.run(20 * MS);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn c6_the_port_is_in_another_subnet() {
    let refused = Some(LeadRefusal::OtherSubnet);
    row("OOOOOOO", S, |sim| sim.lead.foot(true, refused, sim.now));
    // Back in its subnet it looks again.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.others = vec![Other::device(HOME)];
    sim.run(3 * S);
    sim.lead.foot(true, refused, sim.now);
    sim.run(S);
    sim.out.clear();
    sim.lead.foot(true, None, sim.now);
    sim.run(5 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Looking, 0));
    sim.run(2 * S);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn m1_the_computer_slept() {
    let slept = |sim: &mut Sim| {
        // Home notices it in the same word, and has no time until it locks.
        sim.word.resumes += 1;
        sim.word.time = None;
    };
    row("OLLLLLL", 20 * MS, slept);
    for away in [50 * MS, 5 * S, 600 * S] {
        let mut sim = Sim::in_state(LeadState::Giving);
        sim.others = vec![Other::device(HOME)];
        sim.run(3 * S);
        // A Sync has left just before, and its Follow_Up is still to come.
        let sequence = sim.lead.sync_sequence;
        slept(&mut sim);
        sim.lead.tick(sim.word.clone(), sim.now);
        assert_eq!(sim.lead.sent(sequence, sim.now), None);
        sim.out.clear();
        // The local clock stood still, so its time is another one now.
        sim.others[0].ahead += away;
        sim.run(2 * S);
        sim.home(leader(1, 0), HOME + away);
        sim.run(15 * S);
        assert_eq!(sim.out.len(), 0, "{:?}", sim.state());
        sim.run(3 * S);
        assert_eq!(sim.state(), LeadState::Giving);
        assert!(sim.given().iter().all(|(_, ahead)| *ahead == HOME + away));
    }
}

#[test]
fn m2_the_program_starts_again() {
    let mut before = Sim::in_state(LeadState::Giving);
    before.others = vec![Other::device(HOME)];
    before.run(3 * S);
    let config = LeadConfig {
        seen: Some(before.lead.seen()),
        ..LeadConfig::default()
    };
    // The same networks: by itself, after a look and 16 s of lock.
    let mut sim = Sim::new(config.clone());
    assert_eq!(sim.state(), LeadState::Looking);
    sim.home(leader(1, 0), HOME);
    sim.others = vec![Other::device(HOME)];
    sim.run(15 * S);
    assert_eq!(sim.out.len(), 0);
    sim.run(2 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    // Another venue with the same subnets: nothing, and a question.
    let mut sim = Sim::new(config);
    sim.home(leader(8, 0), HOME);
    sim.others = vec![Other::new(0x77, announce(0x77, 249, 248, 0xfe, 0), HOME)];
    sim.run(70 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Asking, 0));
}

#[test]
fn m3_a_person_ends_the_join() {
    row("OOOOOOO", 20 * MS, |sim| sim.lead.end(sim.now));
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.lead.end(sim.now);
    sim.run(100 * S);
    assert_eq!((sim.out.len(), sim.why()), (0, LeadWhy::Ended));
}

#[test]
fn m4_a_person_says_yes() {
    row("LLWGHQL", 20 * MS, Sim::yes);
    // It is no word on jumps to come.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.asks_first();
    sim.yes();
    sim.home(leader(1, 0), HOME + S);
    sim.run(30 * S);
    assert_eq!(sim.asked_jump(), Some(Some(S)));
}

#[test]
fn m5_a_person_says_not_now() {
    let not_now = |sim: &mut Sim| {
        sim.lead.answer(Answer::NotNow, sim.now);
    };
    row("OOWGHQO", 20 * MS, not_now);
    // About a jump at home: the question stays, and so does the time.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.asks_first();
    sim.home(leader(1, 0), HOME + S);
    sim.run(20 * S);
    not_now(&mut sim);
    sim.run(20 * S);
    assert_eq!(sim.state(), LeadState::Holding);
    assert_eq!(sim.asked_jump(), Some(Some(S)));
}

#[test]
fn m6_the_port_is_on_wifi() {
    let refused = Some(LeadRefusal::Wireless);
    row("OOOOOOO", S, |sim| sim.lead.foot(true, refused, sim.now));
}

// ------------------------------------------- a yes is given for one jump

/// The step guard at home lets a step go while the port is quiet: it goes on
/// as with any other jump, once the better clock is gone.
#[test]
fn a_step_let_go_while_it_is_quiet_does_not_stop_it_for_good() {
    for ask in [false, true] {
        let mut sim = Sim::in_state(LeadState::Quiet);
        if ask {
            sim.asks_first();
        }
        sim.word.step_held = true;
        sim.run(5 * S);
        sim.word.step_held = false;
        sim.home(leader(1, 0), HOME + 50 * MS);
        sim.run(5 * S);
        sim.others.clear();
        sim.run(60 * S);
        if ask {
            let jump = sim.asked_jump().expect("asks").expect("a figure");
            assert!((jump - 50 * MS).abs() < MS, "{jump}");
            sim.press();
            sim.run(S);
        }
        assert_eq!(sim.state(), LeadState::Giving, "ask {ask}");
    }
}

/// The other cable out for a moment, the computer asleep, the program started
/// again: none of them passes a jump on that waits.
#[test]
fn a_jump_that_waits_goes_on_waiting_through_a_short_break_of_the_cable() {
    for ask in [false, true] {
        let mut sim = Sim::in_state(LeadState::Giving);
        if ask {
            sim.asks_first();
        }
        let jumped = sim.now;
        sim.home(leader(1, 0), HOME + 3 * S);
        sim.run(if ask { 25 * S } else { 4 * S });
        sim.cable_blinks();
        sim.run(40 * S);
        if ask {
            assert_eq!(sim.first_other_time(), None);
            let jump = sim.asked_jump().expect("asks").expect("a figure");
            assert!((jump - 3 * S).abs() < MS, "{jump}");
            sim.press();
            sim.run(S);
        }
        let (at, ahead) = sim.first_other_time().expect("gives home's time");
        assert_eq!(ahead, HOME + 3 * S);
        assert!(at - jumped >= 16 * S, "{}", at - jumped);
    }
    // Nor does the way back from being off: refused for a moment, or both
    // cables in one network.
    for refused in [false, true] {
        let mut sim = Sim::in_state(LeadState::Giving);
        sim.asks_first();
        sim.home(leader(1, 0), HOME + 3 * S);
        sim.run(25 * S);
        if refused {
            sim.lead.foot(true, Some(LeadRefusal::OtherSubnet), sim.now);
        } else {
            sim.word.own_ports = vec![(2, sim.now)];
        }
        sim.run(S);
        assert_eq!(sim.state(), LeadState::Off);
        sim.lead.foot(true, None, sim.now);
        sim.run(40 * S);
        assert_eq!(sim.first_other_time(), None);
        assert_eq!(sim.asked_jump(), Some(Some(3 * S)));
    }
    // A jump that home takes back never gets there.
    let mut sim = Sim::in_state(LeadState::Giving);
    sim.home(leader(1, 0), HOME + 3 * S);
    sim.run(4 * S);
    sim.cable_blinks();
    sim.run(8 * S);
    sim.home(leader(1, 0), HOME);
    sim.run(40 * S);
    assert_eq!(sim.first_other_time(), None);
    assert_eq!(sim.state(), LeadState::Giving);
}

#[test]
fn a_jump_that_is_not_known_is_asked_about_too() {
    // Home jumps, and the program starts again, or the computer sleeps.
    for slept in [false, true] {
        let mut sim = Sim::in_state(LeadState::Giving);
        sim.asks_first();
        sim.home(leader(1, 0), HOME + 3 * S);
        sim.run(25 * S);
        if slept {
            sim.word.resumes += 1;
        } else {
            let config = LeadConfig {
                seen: Some(sim.lead.seen()),
                comes_back: ComesBack::Ask,
                ..LeadConfig::default()
            };
            sim.lead = alone(config, ME, 8, sim.now);
            sim.lead.foot(true, None, sim.now);
        }
        sim.run(60 * S);
        assert_eq!(sim.first_other_time(), None, "slept {slept}");
        assert_eq!(sim.asked_jump(), Some(None));
        sim.press();
        sim.run(S);
        assert_eq!(sim.state(), LeadState::Giving);
    }
}

#[test]
fn a_held_step_that_goes_back_by_itself_is_no_yes() {
    for back in [50 * MS, 3 * S] {
        let mut sim = Sim::in_state(LeadState::Giving);
        sim.asks_first();
        sim.word.step_held = true;
        sim.run(5 * S);
        sim.word.step_held = false;
        sim.home(leader(1, 0), HOME + back);
        sim.run(60 * S);
        assert_eq!(sim.first_other_time(), None);
        assert_eq!(sim.asked_jump(), Some(Some(back)));
    }
}

/// A yes before the new lock has stood for 16 s waits for that; a jump that
/// is another one by then is asked about anew.
#[test]
fn a_yes_is_for_the_jump_it_was_shown() {
    let pressed = || {
        let mut sim = Sim::in_state(LeadState::Giving);
        sim.asks_first();
        sim.home(leader(1, 0), HOME + 3 * S);
        sim.run(5 * S);
        sim.press();
        sim.run(S);
        sim
    };
    let mut sim = pressed();
    sim.run(12 * S);
    assert_eq!(
        sim.first_other_time().map(|(_, ahead)| ahead),
        Some(HOME + 3 * S)
    );

    let mut sim = pressed();
    sim.home(leader(1, 0), HOME + 503 * S);
    sim.run(60 * S);
    assert_eq!(sim.first_other_time(), None);
    assert_eq!(sim.asked_jump(), Some(Some(503 * S)));

    let mut sim = pressed();
    sim.home_lost();
    sim.run(600 * S);
    sim.home(leader(1, 0), HOME + 503 * S);
    sim.run(60 * S);
    assert_eq!(sim.first_other_time(), None);
    assert_eq!(sim.asked_jump(), Some(Some(503 * S)));
    // Back with the very jump that was agreed to: another moment, asked again.
    let mut sim = pressed();
    sim.home_lost();
    sim.run(600 * S);
    sim.home(leader(1, 0), HOME + 3 * S);
    sim.run(60 * S);
    assert_eq!(sim.first_other_time(), None);
    assert_eq!(sim.asked_jump(), Some(Some(3 * S)));
}

/// Joining is a yes to the first jump, whatever it is; but not for one that
/// home makes after that, nor for a time after the port was quiet.
#[test]
fn joining_is_a_yes_for_the_first_time_only() {
    let start = || {
        let mut sim = Sim::new(LeadConfig {
            comes_back: ComesBack::Ask,
            ..LeadConfig::default()
        });
        sim.home(leader(1, 0), HOME);
        sim.others = vec![Other::device(HOME - 3 * S)];
        sim.run(10 * S);
        sim
    };
    let mut sim = start();
    sim.run(10 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    let mut sim = start();
    sim.home(leader(1, 0), HOME + 500 * S);
    sim.run(60 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Asking, 0));
    let mut sim = start();
    sim.others.push(Other::better(HOME - 3 * S));
    sim.run(5 * S);
    assert_eq!(sim.state(), LeadState::Quiet);
    sim.others.clear();
    sim.run(60 * S);
    assert_eq!((sim.state(), sim.out.len()), (LeadState::Asking, 0));
}

/// Home's leader is silent, though home still takes it for the leader: its
/// name goes 4 s after its last Sync, and comes back with the next, not when
/// another clock is heard at home after that.
#[test]
fn a_dead_clocks_name_goes_4_s_after_its_last_sync() {
    let mut sim = Sim::in_state(LeadState::Giving);
    let last = sim.now;
    let silent = |sim: &mut Sim, sync_ns, patience_ns| {
        let leader = sim.word.leader.as_mut().unwrap();
        (leader.sync_ns, leader.patience_ns) = (sync_ns, patience_ns);
    };
    silent(&mut sim, last, DOUBT_NS);
    sim.run(4 * S + 20 * MS);
    silent(&mut sim, last, STANDBY_NS);
    sim.run(30 * S);
    assert_eq!(sim.why(), LeadWhy::HomeLost);
    let says = sim.announces();
    let named = says.iter().rfind(|(_, says, _)| says.grandmaster == id(1));
    assert!(named.unwrap().0 - last <= 4 * S);
    assert!(says
        .iter()
        .any(|(at, says, _)| { says.grandmaster == ME && *at - last <= 4 * S + 20 * MS }));
    let now = sim.now;
    silent(&mut sim, now, DOUBT_NS);
    sim.run(S);
    assert_eq!((sim.state(), sim.last_name()), (LeadState::Giving, id(1)));
}

#[test]
fn it_says_when_it_has_not_noticed_a_sleep_yet() {
    let mut sim = Sim::in_state(LeadState::Giving);
    assert!(sim.lead.awake(0) && !sim.lead.awake(1));
    sim.word.resumes = 1;
    sim.word.time = None;
    sim.run(20 * MS);
    assert!(sim.lead.awake(1));
    assert_eq!(sim.state(), LeadState::Looking);
}

// ------------------------------------------------------ what strangers do

#[test]
fn another_domain_that_has_gone_does_not_keep_it_off() {
    let mut sim = Sim::in_state(LeadState::Giving);
    let mut stray = Other::better(HOME);
    stray.domain = 111;
    sim.cable_blinks();
    sim.others = vec![stray];
    sim.run(8 * S);
    assert_eq!(sim.why(), LeadWhy::OtherDomain(111));
    // As long as it is there, nothing.
    sim.out.clear();
    sim.run(60 * S);
    assert_eq!(sim.out.len(), 0);
    sim.others.clear();
    sim.run(9 * S);
    assert_eq!(sim.state(), LeadState::Off);
    sim.run(12 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    // Or as soon as a clock of its own domain counts there.
    let mut sim = Sim::in_state(LeadState::Giving);
    let mut stray = Other::better(HOME);
    stray.domain = 111;
    sim.cable_blinks();
    sim.others = vec![stray];
    sim.run(8 * S);
    sim.others.push(Other::device(HOME));
    sim.run(12 * S);
    assert_eq!(sim.state(), LeadState::Giving);
}

fn asks_for_the_time(sim: &mut Sim, from: ClockIdentity) {
    let mut asks = Other::device(0).header(ptp::DELAY_REQ);
    asks.source.clock = from;
    let request = ptp::write(&asks, &Message::DelayReq { origin_ns: 0 }).unwrap();
    sim.lead.hear(&request, sim.now, None);
}

#[test]
fn a_burst_of_names_does_not_make_it_forget_the_network() {
    let mut sim = Sim::in_state(LeadState::Giving);
    let real = [id(1), id(2), id(3)];
    let hear = |sim: &mut Sim, seconds: i64| {
        for _ in 0..seconds {
            for device in real {
                asks_for_the_time(sim, device);
            }
            sim.run(S);
        }
    };
    let burst = |sim: &mut Sim| {
        for n in 0..70u8 {
            let mut name = id(n);
            name.0[1] = 0x99;
            asks_for_the_time(sim, name);
        }
    };
    hear(&mut sim, 100);
    burst(&mut sim);
    hear(&mut sim, 3);
    let known = sim.lead.seen().other.devices;
    assert!(
        real.iter().all(|device| known.contains(device)),
        "{known:?}"
    );
    assert!(known.len() <= NAMES_KEPT);
    sim.cable_blinks();
    // Also when it comes in the middle of the look.
    sim.run(S);
    burst(&mut sim);
    hear(&mut sim, 6);
    sim.run(S);
    assert_eq!(sim.state(), LeadState::Giving);
    // A new device takes the place of one of those heard once.
    for _ in 0..70 {
        asks_for_the_time(&mut sim, id(9));
        hear(&mut sim, 1);
    }
    let known = sim.lead.seen().other.devices;
    assert!(known.contains(&id(9)) && real.iter().all(|device| known.contains(device)));
}

#[test]
fn a_crowd_of_worse_clocks_does_not_hide_a_better_one() {
    let mut sim = Sim::in_state(LeadState::Giving);
    for n in 0..16 {
        let crowd = Other::new(0x50 + n, announce(0x50 + n, 255, 248, 0xfe, 0), HOME);
        sim.others.push(crowd);
    }
    sim.run(10 * S);
    assert_eq!(sim.state(), LeadState::Giving);
    sim.others.push(Other::better(HOME));
    sim.run(4 * S);
    assert_eq!(sim.why(), LeadWhy::BetterClock(port(0x21)));
    sim.run(60 * S);
    assert_eq!(sim.why(), LeadWhy::BetterClock(port(0x21)));
}

// ------------------------------------------------------ whatever happens

#[test]
fn the_table_has_each_row_once_and_in_order() {
    for (n, (event, _)) in table::TABLE.iter().enumerate() {
        assert_eq!(*event as usize, n);
    }
}

#[test]
fn what_is_known_of_a_network_is_bounded_and_the_newest() {
    let mut kept = Vec::new();
    let names: Vec<_> = (0..40).map(id).collect();
    // A burst takes the free places and no other.
    for name in &names {
        NetworkSeen::learn(&mut kept, *name, false, |_| false);
    }
    assert_eq!(kept, names[..NAMES_KEPT]);
    // One heard for long takes that of the oldest not heard lately.
    NetworkSeen::learn(&mut kept, id(35), true, |name| name == id(0));
    assert_eq!((kept[0], kept[1], kept.len()), (id(0), id(2), NAMES_KEPT));
    assert_eq!(kept.last(), Some(&id(35)));
    NetworkSeen::learn(&mut kept, id(36), true, |_| true);
    assert!(!kept.contains(&id(36)));
    // One device is enough where only one was ever seen, else two.
    let seen = |devices: &[u8]| NetworkSeen {
        devices: devices.iter().map(|n| id(*n)).collect(),
        ..NetworkSeen::default()
    };
    assert!(seen(&[1]).fits(&[], &[id(1)]));
    assert!(!seen(&[1, 2]).fits(&[], &[id(1), id(1)]));
    assert!(seen(&[1, 2, 3]).fits(&[id(1)], &[id(3)]));
}

#[test]
fn a_delay_req_is_answered_with_the_time_given() {
    let mut sim = Sim::in_state(LeadState::Giving);
    let mut asks = Other::device(0).header(ptp::DELAY_REQ);
    asks.correction = 77 << 16;
    let request = ptp::write(&asks, &Message::DelayReq { origin_ns: 0 }).unwrap();
    let reply = sim.lead.hear(&request, sim.now + 5, None).unwrap();
    let (header, message) = ptp::parse(&reply).unwrap();
    assert_eq!((header.correction, header.sequence_id), (77 << 16, 0));
    assert_eq!(
        message,
        Message::DelayResp {
            receive_ns: sim.now + 5 + HOME,
            requesting: port(0x20)
        }
    );
    // A flood is answered up to its limits, and nothing at all when quiet.
    let mut answered = 0;
    for n in 0..10_000i64 {
        let at = sim.now + n * S / 10_000;
        answered += usize::from(sim.lead.hear(&request, at, None).is_some());
    }
    assert!(answered < 200, "{answered}");
    let mut quiet = Sim::in_state(LeadState::Quiet);
    assert_eq!(quiet.lead.hear(&request, quiet.now, None), None);
}

/// Random things in random order: never a message but from a port that gives
/// time ([`Sim::keep`] checks each), never a grandmaster's name on time that
/// is not its own.
#[test]
fn random_orders_of_events_never_put_a_name_on_another_time() {
    let mut random = 1u64;
    let mut draw = |n: u64| {
        random = mix(random);
        random % n
    };
    for _ in 0..400 {
        let mut sim = Sim::new(LeadConfig {
            comes_back: if draw(2) == 0 {
                ComesBack::Ask
            } else {
                ComesBack::ByItself
            },
            ..LeadConfig::default()
        });
        // What home's time was, since when, and whose.
        let mut history = vec![(sim.now, None)];
        for _ in 0..25 {
            match draw(16) {
                0..=3 => sim.home(
                    leader(1 + draw(2) as u8, draw(3) as u16),
                    HOME + draw(3) as i64 * S,
                ),
                4 => sim.home_lost(),
                5 => sim.word.time = None,
                6 => sim.word.step_held = sim.word.time.is_some() && draw(2) == 0,
                7 => sim.others.push(Other::device(HOME + draw(2) as i64 * S)),
                8 => sim.others.push(Other::better(HOME)),
                9 => sim.others.clear(),
                10 => sim.lead.foot(draw(2) == 0, None, sim.now),
                11 => sim.yes(),
                12 => {
                    sim.word.resumes += 1;
                    sim.word.time = None;
                }
                13 => sim.word.circle_ns = Some(sim.now),
                14 => sim.word.returns += 1,
                _ => sim
                    .others
                    .push(Other::new(0x50, announce(1, 128, 6, 0x29, 1), HOME)),
            }
            let good = sim.word.time.filter(|_| !sim.word.step_held);
            let named = sim.word.leader.as_ref().map(|l| l.announce.grandmaster);
            history.push((sim.now, good.map(|t| t.ptp_ref).zip(named)));
            sim.run(20 * MS + draw(20_000) as i64 * MS);
        }
        let mut name = None;
        for out in &sim.out {
            match out.message {
                Message::Announce(says) => name = Some(says.grandmaster),
                Message::FollowUp { precise_origin_ns } if name != Some(ME) => {
                    let pair = (precise_origin_ns - out.at, name.expect("named first"));
                    // Home had that time under that name now or up to 4 s ago.
                    let had = history.iter().enumerate().any(|(n, (from, what))| {
                        let until = history.get(n + 1).map_or(i64::MAX, |next| next.0);
                        *what == Some(pair)
                            && *from <= out.at
                            && out.at <= until.saturating_add(DOUBT_NS + 20 * MS)
                    });
                    assert!(had, "{pair:?} at {}", out.at);
                }
                _ => {}
            }
        }
    }
}

/// What a port sends, and when, while random things befall it.
fn random_run(seed: u64, config: LeadConfig) -> Vec<(i64, Vec<u8>)> {
    let mut random = mix(seed ^ 0x966d_95a9);
    let mut draw = |n: u64| {
        random = mix(random);
        random % n
    };
    let mut sim = Sim::new(config);
    for _ in 0..25 {
        match draw(14) {
            0..=4 => sim.home(
                leader(1 + draw(2) as u8, draw(3) as u16),
                HOME + draw(3) as i64 * S + draw(2_000) as i64,
            ),
            5 => sim.home_lost(),
            6 => sim.word.step_held = sim.word.time.is_some() && draw(2) == 0,
            7 => sim.others.push(Other::device(HOME + draw(2) as i64 * S)),
            8 => sim.others.push(Other::better(HOME)),
            9 => sim.others.clear(),
            10 => sim.lead.foot(draw(3) != 0, None, sim.now),
            11 => sim.yes(),
            12 => {
                sim.word.resumes += 1;
                sim.word.time = None;
            }
            _ => sim.word.circle_ns = Some(sim.now),
        }
        sim.run(20 * MS + draw(20_000) as i64 * MS);
    }
    sim.raw
}

#[test]
fn whatever_bytes_come_nothing_panics() {
    let mut sim = Sim::in_state(LeadState::Giving);
    let mut other = Other::device(HOME);
    other.path = vec![id(1), id(2)];
    let whole = other.announcement();
    let mut random = 3u64;
    for _ in 0..200_000 {
        random = mix(random);
        let mut bytes = whole.clone();
        bytes[random as usize % whole.len()] = (random >> 32) as u8;
        bytes[0] = (random >> 40) as u8 & 0x0f;
        bytes.truncate((random >> 16) as usize % (whole.len() + 1));
        sim.now += 1000;
        sim.lead.hear(&bytes, sim.now, None);
    }
    sim.run(S);
}

#[test]
fn the_kinds_sent_are_these() {
    let sim = {
        let mut sim = Sim::in_state(LeadState::Giving);
        sim.run(8 * S);
        sim
    };
    let count = |kind| {
        sim.out
            .iter()
            .filter(|o| o.header.message_type == kind)
            .count()
    };
    assert_eq!([ptp::ANNOUNCE, SYNC, FOLLOW_UP].map(count), [8, 64, 64]);
}

/// Every cell that the test of its row comes to is held by it: changed to
/// something else, that test fails. The others are never looked at there, as
/// the port does not ask about home while it is off or looks, say; what
/// follows then is still in the row's list of states.
#[test]
#[ignore = "changes the table 287 times"]
fn every_cell_is_held_by_the_test_of_its_row() {
    type Tests = &'static [fn()];
    #[rustfmt::skip]
    let rows: [Tests; 41] = [
        &[h1_home_is_locked],
        &[h2_home_is_locked_and_the_other_networks_time_is_far_off],
        &[h3_home_is_unlocked_for_a_moment],
        &[h4_homes_leader_is_lost],
        &[h5_home_slews],
        &[h6_home_steps, h6_home_steps_and_a_person_is_asked],
        &[h7_home_holds_back_a_step],
        &[h8_the_step_held_back_is_accepted],
        &[h9_another_grandmaster_carries_homes_time_on],
        &[h10_another_grandmaster_has_another_time],
        &[h11_the_grandmaster_says_something_else_of_its_time],
        &[h12_this_computers_own_clock_leads_home],
        &[h13_home_is_not_recognised],
        &[h14_the_time_runs_in_a_circle],
        &[h15_homes_time_arrives_badly],
        &[b1_no_clock_is_there],
        &[b2_a_worse_clock_is_there],
        &[b3_a_worse_clock_does_not_give_way],
        &[b4_the_same_grandmaster_comes_by_another_way],
        &[b5_another_is_nearer_to_the_same_grandmaster],
        &[b6_a_better_clock_gives_time],
        &[b7_a_claim_without_syncs_is_said_and_not_obeyed],
        &[b8_homes_grandmasters_name_with_another_time],
        &[b9_the_clock_it_was_quiet_for_is_gone],
        &[b10_both_cables_are_in_one_network],
        &[b11_another_uses_its_name],
        &[b12_its_own_time_comes_back],
        &[b13_a_worse_clock_passes_time_on],
        &[b14_clocks_in_another_domain_only],
        &[c1_the_cable_is_out],
        &[c2_the_cable_is_in_again_after_5_s],
        &[c3_the_cable_is_in_again_after_a_minute],
        &[c4_the_cable_is_in_again_after_ten_minutes],
        &[c5_the_other_network_is_not_recognised],
        &[c6_the_port_is_in_another_subnet],
        &[m1_the_computer_slept],
        &[m2_the_program_starts_again],
        &[m3_a_person_ends_the_join],
        &[m4_a_person_says_yes],
        &[m5_a_person_says_not_now],
        &[m6_the_port_is_on_wifi],
    ];
    std::panic::set_hook(Box::new(|_| {}));
    let (mut free, mut held_cells, mut unseen) = (Vec::new(), 0, Vec::new());
    for ((event, cells), tests) in table::TABLE.iter().zip(rows) {
        for (state, cell) in STATES.into_iter().zip(cells) {
            // Off for what does something, waiting or off for what does not.
            let other = match cell {
                Cell::Never => continue,
                Cell::To(LeadState::Off) => Cell::Stay,
                _ => Cell::To(LeadState::Off),
            };
            let other = if state == LeadState::Off && *cell == Cell::Stay {
                Cell::To(LeadState::Waiting)
            } else {
                other
            };
            table::REACHED.set(false);
            table::CHANGED.set(Some((*event, state, other)));
            let held = tests
                .iter()
                .any(|test| std::panic::catch_unwind(test).is_err());
            table::CHANGED.set(None);
            let name = format!("{event:?}{}", letter(state));
            if held {
                held_cells += 1;
            } else if table::REACHED.get() {
                free.push(name);
            } else {
                unseen.push(name);
            }
        }
    }
    let _ = std::panic::take_hook();
    println!("held: {held_cells}; never looked at: {unseen:?}");
    assert_eq!(free, Vec::<String>::new());
}
