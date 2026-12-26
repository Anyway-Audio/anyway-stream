// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The rules against a machine that behaves as real ones do: refusals are
//! few and shared by its ports, and it can be off, firewalled or lossy.

use super::*;

/// A tenth of a second: how often the world is looked at.
const STEP: i64 = S / 10;

/// What listens on a port of the machine.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Port {
    Closed,
    /// A receiver that sends no reports.
    Open,
    Reporting,
}

/// The receiver's machine, and the way to it.
struct World {
    now: i64,
    seed: u64,
    on: bool,
    pings: bool,
    /// On the sender's own network: ARP tells of it.
    near: bool,
    /// Whether it says that a port is closed, and the refusals it still
    /// has: one more a second, six at most, as Linux has it.
    refuses: bool,
    tokens: f64,
    /// In a thousand, each way.
    loss: u64,
    /// When ARP last found it: the system forgets it later.
    found: i64,
    /// The ARP table says that nobody has the address, wrongly.
    misled: bool,
}

/// One stream to it.
struct Stream {
    judge: Judge,
    port: Port,
    state: KeepAliveState,
    sending: Sending,
    packets: u32,
    next_ask: i64,
    middle: u32,
    /// The newest report of ours that reached the receiver.
    heard: u32,
    /// Packets that left in the last step.
    left: u32,
}

impl World {
    fn new() -> World {
        World {
            now: 0,
            seed: 7,
            on: true,
            pings: true,
            near: true,
            refuses: true,
            tokens: 6.0,
            loss: 0,
            found: 0,
            misled: false,
        }
    }

    fn chance(&mut self) -> u64 {
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.seed >> 33) % 1000
    }

    fn lost(&mut self) -> bool {
        self.loss > 0 && self.chance() < self.loss
    }

    /// A tenth of a second for the streams, which know `machines` (one for
    /// each process they belong to).
    fn step(&mut self, streams: &mut [Stream], machines: &mut [Machine]) {
        self.now += STEP;
        let now = self.now;
        let processes = machines.len();
        let of = |n: usize| n % processes;
        self.tokens = (self.tokens + 0.1).min(6.0);
        if self.on {
            self.found = now;
        }
        // What reaches a closed port, in the order of chance.
        let mut at_closed = Vec::new();
        for (n, s) in streams.iter_mut().enumerate() {
            s.left = match s.sending {
                Sending::All => 100,
                Sending::Look => 2,
                Sending::None => 0,
            };
            s.packets = s.packets.wrapping_add(s.left);
            if s.port == Port::Closed {
                at_closed.extend(std::iter::repeat_n(Some(n), s.left as usize));
            }
            if now < s.next_ask || machines[of(n)].looked_at(now) {
                continue;
            }
            s.next_ask = now + if s.judge.stopped() { ASK_NS } else { 4 * S };
            s.middle += 1;
            s.judge.report_sent(s.middle, now);
            if self.on && !self.lost() {
                match s.port {
                    Port::Reporting => s.heard = s.middle,
                    // It uses up a refusal, and is none of the stream's.
                    _ => at_closed.push(None),
                }
            }
            if s.port == Port::Reporting && self.on && !self.lost() {
                s.judge.report(s.heard, false, now);
            }
        }
        // Pings are asked beside a look too.
        for (n, _) in streams.iter().enumerate() {
            let due = (now / STEP + n as i64) % 10 == 0;
            if due && self.on && self.pings && !self.lost() && !self.lost() {
                machines[of(n)].answered(now);
            }
        }
        while self.on && self.refuses && !at_closed.is_empty() {
            if self.tokens < 1.0 {
                break;
            }
            self.tokens -= 1.0;
            let pick = self.chance() as usize * 1009 % at_closed.len();
            if let Some(n) = at_closed.swap_remove(pick) {
                streams[n].judge.refused(&mut machines[of(n)], now);
            }
        }
        for (n, s) in streams.iter_mut().enumerate() {
            if now % S == 0 {
                // An entry that nobody answers is given up after a while.
                let found = now - self.found < 40 * S && !self.misled;
                let there = self.near.then_some(found);
                s.judge.neighbour(there, now);
            }
            if now % (S / 5) == 0 {
                let packets = s.packets;
                (s.state, s.sending) = s.judge.judge(&mut machines[of(n)], packets, now);
            }
        }
    }
}

fn stream(id: u64, policy: KeepAlive, port: Port) -> Stream {
    Stream {
        judge: Judge::new(id, policy, 0),
        port,
        state: KeepAliveState::Listening,
        sending: Sending::All,
        packets: 0,
        next_ask: 0,
        middle: id as u32 * 1_000_000 + 1,
        heard: 0,
        left: 0,
    }
}

/// What a process with `streams` streams to one machine knows at first.
fn machine(streams: i64) -> Machine {
    Machine {
        streams,
        ..Machine::default()
    }
}

/// One stream and its world.
struct Run {
    world: World,
    streams: Vec<Stream>,
    machines: Vec<Machine>,
}

impl Run {
    /// `n` streams of one process.
    fn many(n: u64, policy: KeepAlive, port: Port) -> Run {
        Run {
            world: World::new(),
            streams: (0..n).map(|id| stream(id, policy, port)).collect(),
            machines: vec![machine(n as i64)],
        }
    }

    fn new(policy: KeepAlive, port: Port) -> Run {
        Run::many(1, policy, port)
    }

    /// Each stream in a process of its own.
    fn apart(mut self) -> Run {
        self.machines = self.streams.iter().map(|_| machine(1)).collect();
        self
    }

    fn step(&mut self) {
        self.world.step(&mut self.streams, &mut self.machines);
    }

    fn seconds(&mut self, n: i64) -> KeepAliveState {
        for _ in 0..10 * n {
            self.step();
        }
        self.state()
    }

    fn state(&self) -> KeepAliveState {
        self.streams[0].state
    }

    fn ports(&mut self, port: Port) {
        self.streams.iter_mut().for_each(|s| s.port = port);
    }

    /// Every receiver that reports closes with a goodbye.
    fn close(&mut self) {
        let now = self.world.now;
        for s in &mut self.streams {
            assert!(s.judge.report(s.heard, true, now));
            s.port = Port::Closed;
        }
    }

    /// Seconds until the first stream stops (or goes on), `most` at most.
    fn until(&mut self, stopped: bool, most: i64) -> Option<f64> {
        (1..=10 * most)
            .find(|_| {
                self.step();
                self.state().is_stopped() == stopped
            })
            .map(|n| n as f64 / 10.0)
    }

    /// Packets a second that leave, of all streams, over `n` seconds.
    fn rate(&mut self, n: i64) -> f64 {
        let mut left = 0;
        for _ in 0..10 * n {
            self.step();
            left += self.streams.iter().map(|s| s.left).sum::<u32>();
        }
        f64::from(left) / n as f64
    }
}

const HOUR: i64 = 3600;
const STOPPING: [KeepAlive; 2] = [KeepAlive::Stop, KeepAlive::Strict];

#[test]
fn a_receiver_that_reports_is_never_stopped() {
    for policy in STOPPING {
        for pings in [true, false] {
            let mut run = Run::new(policy, Port::Reporting);
            run.world.pings = pings;
            run.world.near = false;
            assert_eq!(run.until(true, 3 * HOUR), None);
            assert_eq!(run.state(), KeepAliveState::Reporting);
        }
    }
}

/// Its machine goes: whatever showed it before, within 60 s.
#[test]
fn one_that_was_heard_and_falls_silent_is_stopped_within_60_s() {
    for policy in STOPPING {
        for (port, pings, near) in [
            (Port::Reporting, true, false),
            (Port::Reporting, false, false),
            (Port::Reporting, true, true),
            (Port::Open, true, false),
            (Port::Open, true, true),
        ] {
            let mut run = Run::new(policy, port);
            (run.world.pings, run.world.near) = (pings, near);
            assert!(!run.seconds(100).is_stopped());
            run.world.on = false;
            let after = run.until(true, 60).expect("stopped");
            assert!(after > 35.0, "{after}");
            // Nothing of the stream goes to a machine that is off.
            assert_eq!(run.rate(HOUR), 0.0, "{port:?} {pings} {near}");
            run.world.on = true;
            let back = run.until(false, 15).expect("back");
            assert!(
                back < if port == Port::Reporting { 3.0 } else { 8.0 },
                "{back}"
            );
        }
    }
}

#[test]
fn one_never_heard_goes_on_with_a_warning_and_stops_under_strict() {
    let mut run = Run::new(KeepAlive::Stop, Port::Open);
    (run.world.pings, run.world.near) = (false, false);
    assert_eq!(run.seconds(14), KeepAliveState::Listening);
    assert_eq!(run.seconds(2), KeepAliveState::Unheard);
    assert_eq!(run.until(true, 24 * HOUR), None);

    // ARP is no sign of the receiver, for strict.
    for near in [false, true] {
        let mut run = Run::new(KeepAlive::Strict, Port::Open);
        (run.world.pings, run.world.near) = (false, near);
        let after = run.until(true, 60).expect("stopped");
        assert!((55.0..56.0).contains(&after), "{after}");
        assert_eq!(run.state(), KeepAliveState::Stopped(StopReason::NeverHeard));
        assert_eq!(run.rate(HOUR), 0.0);
        run.world.pings = true;
        assert!(run.until(false, 10).is_some());
    }
}

#[test]
fn an_address_nobody_has_stops_and_comes_back() {
    let mut run = Run::new(KeepAlive::Stop, Port::Open);
    (run.world.on, run.world.found) = (false, -HOUR * S);
    let after = run.until(true, 20).unwrap();
    assert!(after < 9.0, "{after}");
    assert_eq!(run.state(), KeepAliveState::Stopped(StopReason::Absent));
    assert_eq!(run.rate(HOUR), 0.0);
    // A machine that answers nothing but ARP is right too.
    (run.world.on, run.world.pings, run.world.refuses) = (true, false, false);
    assert!(run.until(false, 10).is_some());
    assert_eq!(run.until(true, HOUR), None);
}

/// The table of a card may be wrong while the receiver answers.
#[test]
fn an_address_missing_from_the_table_does_not_stop_one_that_answers() {
    for port in [Port::Reporting, Port::Open] {
        let mut run = Run::new(KeepAlive::Stop, port);
        run.world.misled = true;
        assert_eq!(run.until(true, HOUR), None);
    }
}

#[test]
fn a_refused_port_stops_after_30_s_and_stays_stopped() {
    for policy in STOPPING {
        let mut run = Run::new(policy, Port::Closed);
        let after = run.until(true, 60).expect("stopped");
        assert!((30.0..36.0).contains(&after), "{after}");
        assert_eq!(run.state(), KeepAliveState::Stopped(StopReason::Refused));
        assert!(run.rate(HOUR) < 1.0);
        assert_eq!(run.streams[0].judge.stops(), 1);
        // Another maker's receiver starts there.
        run.ports(Port::Open);
        let back = run.until(false, 20).expect("open");
        assert!(back < 15.0, "{back}");
        assert_eq!(run.until(true, HOUR), None);
    }
}

/// Eight streams share the machine's one refusal a second: seven of eight
/// closed ports say nothing at any time. All in one process, or each in
/// its own.
#[test]
fn eight_streams_to_one_closed_machine_stay_stopped() {
    for (port, goodbye) in [
        (Port::Reporting, true),
        (Port::Reporting, false),
        (Port::Open, false),
    ] {
        for apart in [false, true] {
            let mut run = Run::many(8, KeepAlive::Stop, port);
            if apart {
                run = run.apart();
            }
            run.seconds(30);
            match goodbye {
                true => run.close(),
                false => run.ports(Port::Closed),
            }
            run.seconds(if goodbye { 20 } else { 75 });
            let still = run.streams.iter().filter(|s| !s.state.is_stopped()).count();
            let rate = run.rate(1200);
            let stops = run.streams.iter().map(|s| s.judge.stops()).max().unwrap();
            println!("{port:?} goodbye {goodbye} apart {apart}: {still} on, {rate:.1}/s, {stops}");
            assert!(still <= 1, "{still} of 8 go on");
            match apart {
                false => {
                    assert!(rate < 15.0, "{rate}");
                    assert!(stops <= 3, "{stops}");
                }
                // They cannot take turns: a trial goes wrong now and then,
                // ever more rarely. They sent 8000 a second.
                true => assert!(rate < 80.0, "{rate}"),
            }
            // One of them is opened again.
            run.streams[3].port = Port::Open;
            let back = (0..900).find(|_| {
                run.step();
                run.streams[3].state == KeepAliveState::MachineOnly
            });
            assert!(back.is_some() || apart);
        }
    }
}

/// Many receivers without reports end at once: each stream has a refusal
/// only now and then, and all of them stop all the same.
#[test]
fn many_streams_to_one_closed_machine_all_stop() {
    for (n, most) in [(16, 120), (32, 240), (64, 480)] {
        let mut run = Run::many(n, KeepAlive::Stop, Port::Open);
        run.seconds(30);
        run.ports(Port::Closed);
        run.seconds(most);
        let on = run.streams.iter().filter(|s| !s.state.is_stopped()).count();
        assert_eq!(on, 0, "of {n} after {most} s");
        // And each comes back.
        run.ports(Port::Open);
        run.seconds(8 * n as i64 + 60);
        assert!(run.streams.iter().all(|s| !s.state.is_stopped()), "{n}");
    }
}

/// One receiver that is started again now and then is refused for a moment
/// each time: that is no closed port.
#[test]
fn restarts_a_minute_apart_stop_nothing() {
    let mut run = Run::new(KeepAlive::Stop, Port::Open);
    run.seconds(100);
    for _ in 0..50 {
        run.ports(Port::Closed);
        run.seconds(2);
        run.ports(Port::Open);
        assert_eq!(run.until(true, 58), None);
    }
}

/// Nor is it with many streams to that machine: the others are not refused,
/// so its few refusals are not many streams' by chance.
#[test]
fn one_of_many_restarts_and_is_not_stopped() {
    for n in [1, 8, 16, 32, 64] {
        for every in [35, 60, 90] {
            let mut run = Run::many(n, KeepAlive::Stop, Port::Open);
            run.seconds(100);
            for _ in 0..50 {
                run.streams[0].port = Port::Closed;
                run.seconds(2);
                run.streams[0].port = Port::Open;
                run.seconds(every - 2);
            }
            let stops: u64 = run.streams.iter().map(|s| s.judge.stops()).sum();
            assert_eq!(stops, 0, "one of {n}, every {every} s");
        }
    }
}

/// A receiver opened long after the send, on a machine that answers no ping
/// but refuses a closed port: ARP shows it.
#[test]
fn one_that_answers_no_ping_is_found_when_it_opens_late() {
    let mut run = Run::new(KeepAlive::Stop, Port::Closed);
    run.world.pings = false;
    assert!(run.until(true, 60).is_some());
    run.seconds(HOUR);
    run.ports(Port::Open);
    let back = run.until(false, 30).expect("found");
    assert!(back < 16.0, "{back}");
    assert_eq!(run.until(true, HOUR), None);
    // Another port of that machine refused once is no reason against it.
    let mut run = Run::many(2, KeepAlive::Stop, Port::Open);
    run.world.pings = false;
    run.streams[1].port = Port::Closed;
    run.seconds(100);
    run.world.on = false;
    assert!(run.until(true, 60).is_some());
    run.seconds(100);
    run.world.on = true;
    assert!(run.until(false, 5).is_some());
}

/// One cable fault for sixteen receivers without reports: nobody refused
/// anything, so all of them go on together when the machine answers.
#[test]
fn after_a_cable_fault_all_go_on_at_once() {
    for (pings, near) in [(true, true), (true, false), (false, true)] {
        let mut run = Run::many(16, KeepAlive::Stop, Port::Open);
        (run.world.pings, run.world.near) = (pings, near);
        run.seconds(30);
        run.world.on = false;
        run.seconds(90);
        assert!(run.streams.iter().all(|s| s.state.is_stopped()));
        run.world.on = true;
        run.seconds(4);
        let back = run.streams.iter().filter(|s| s.sending == Sending::All);
        assert_eq!(back.count(), 16, "{pings} {near}");
        assert_eq!(run.until(true, HOUR), None);
    }
}

/// Restarted again and again: no wait is longer than a minute and a look.
#[test]
fn a_receiver_that_restarts_often_waits_a_minute_at_most() {
    let mut run = Run::new(KeepAlive::Stop, Port::Open);
    run.seconds(100);
    let mut longest = 0.0f64;
    for _ in 0..30 {
        run.ports(Port::Closed);
        run.seconds(1);
        run.ports(Port::Open);
        longest = longest.max(run.until(false, HOUR).expect("back"));
        run.seconds(20);
    }
    assert!((30.0..75.0).contains(&longest), "{longest}");
}

/// Closed, and then its computer is shut down: the refusals end, and so
/// does everything else.
#[test]
fn a_machine_switched_off_after_a_goodbye_gets_nothing() {
    for policy in STOPPING {
        for (pings, near) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut run = Run::new(policy, Port::Reporting);
            (run.world.pings, run.world.near) = (pings, near);
            run.seconds(30);
            run.close();
            let after = run.until(true, 10).expect("stopped");
            assert!((4.9..6.0).contains(&after), "{after}");
            run.seconds(14);
            run.world.on = false;
            let packets = run.rate(HOUR) * HOUR as f64;
            if near && !pings && policy == KeepAlive::Stop {
                // Only the ARP table shows this one, and that is late to
                // forget it: one wrong trial, till it does.
                assert!(packets < 50_000.0, "{packets}");
                assert!(run.streams[0].judge.stops() <= 2);
            } else {
                assert!(packets < 360.0, "{pings} {near}: {packets}");
                assert_eq!(run.streams[0].judge.stops(), 1);
            }
        }
    }
}

/// A goodbye ends the receiver that says it, not the stream for the next:
/// one without reports, there in time, or a little late, or much later.
#[test]
fn after_a_goodbye_the_next_receiver_has_the_stream() {
    for (late, most) in [(0, 0.0), (2, 0.0), (4, 15.0), (60, 15.0)] {
        for policy in STOPPING {
            let mut run = Run::new(policy, Port::Reporting);
            run.seconds(30);
            run.close();
            run.seconds(late);
            run.ports(Port::Open);
            let mut silent = 0.0;
            for _ in 0..6000 {
                run.step();
                silent += f64::from(u8::from(run.streams[0].sending != Sending::All)) / 10.0;
            }
            assert!(silent <= most, "{late}: silent for {silent} s");
            assert_eq!(run.state(), KeepAliveState::MachineOnly);
        }
    }
}

/// One that is started again at once answers the report that the goodbye
/// itself brought, sent in the same moment, and the next with its schedule,
/// which may be after the 5 s.
#[test]
fn a_receiver_started_again_at_once_is_known_by_its_first_answer() {
    let mut run = Run::new(KeepAlive::Stop, Port::Reporting);
    run.seconds(30);
    run.close();
    let (now, judge) = (run.world.now, &mut run.streams[0].judge);
    judge.report_sent(77, now);
    assert!(judge.report(77, false, now + S / 5));
    assert!(judge.goodbye.is_some());
    let machine = &mut run.machines[0];
    machine.answered(now);
    assert_eq!(
        judge.judge(machine, 0, now + S / 5).0,
        KeepAliveState::Reporting
    );
    assert!(judge.goodbye.is_none(), "another receiver, and it reports");
}

/// It crashes and another without reports has its port, or its reports are
/// shut off: no gap.
#[test]
fn reports_that_end_while_the_machine_answers_cost_nothing() {
    for policy in STOPPING {
        let mut run = Run::new(policy, Port::Reporting);
        run.seconds(30);
        run.ports(Port::Open);
        assert_eq!(run.until(true, HOUR), None);
        assert_eq!(run.state(), KeepAliveState::MachineOnly);
    }
}

/// A firewall that comes later and drops every answer. On the own network
/// ARP still shows the machine: the stream goes on, with the warning.
/// Behind a router nothing does, and it stops until something is heard.
#[test]
fn a_firewall_that_comes_later() {
    for (policy, near, stops) in [
        (KeepAlive::Stop, true, false),
        (KeepAlive::Stop, false, true),
        (KeepAlive::Strict, true, true),
    ] {
        let mut run = Run::new(policy, Port::Reporting);
        run.world.near = near;
        run.seconds(30);
        run.ports(Port::Open);
        run.world.pings = false;
        assert_eq!(run.until(true, 60).is_some(), stops);
        run.seconds(HOUR);
        assert_eq!(run.state().is_stopped(), stops);
        assert_eq!(run.state() == KeepAliveState::Unheard, !stops);
        run.world.pings = true;
        assert!(!run.seconds(10).is_stopped());
    }
}

/// What gets lost, and refusals forged beside reports.
#[test]
fn loss_and_forged_refusals_stop_no_receiver() {
    for port in [Port::Reporting, Port::Open] {
        let mut run = Run::new(KeepAlive::Stop, port);
        run.world.loss = 300;
        assert_eq!(run.until(true, 24 * HOUR), None);
    }
    let mut run = Run::new(KeepAlive::Stop, Port::Reporting);
    for _ in 0..10 * HOUR {
        run.step();
        let now = run.world.now;
        run.streams[0].judge.refused(&mut run.machines[0], now);
        assert!(!run.state().is_stopped());
    }
}

#[test]
fn a_report_that_names_no_report_of_ours_is_no_sign() {
    let mut run = Run::new(KeepAlive::Stop, Port::Reporting);
    (run.world.pings, run.world.near) = (false, false);
    run.seconds(20);
    let caught = run.streams[0].heard;
    run.world.on = false;
    let mut stopped = None;
    for n in 0..HOUR {
        run.seconds(1);
        let (now, judge) = (run.world.now, &mut run.streams[0].judge);
        // Forged, and caught and played again.
        assert!(!judge.report(0, false, now) && !judge.report(0, true, now));
        assert!(!judge.report(0xdead_beef, true, now));
        judge.report(caught, false, now);
        if stopped.is_none() && run.state().is_stopped() {
            stopped = Some(n);
        }
        assert!(stopped.is_none() || run.state().is_stopped());
    }
    assert!(stopped.is_some_and(|n| n < 60), "{stopped:?}");
    // An old goodbye does not end a stream answered since.
    let mut run = Run::new(KeepAlive::Stop, Port::Reporting);
    run.seconds(20);
    let old = run.streams[0].heard;
    run.seconds(20);
    let now = run.world.now;
    run.streams[0].judge.report(old, true, now);
    assert!(!run.streams[0].judge.doubtful());
}

/// Time in which this machine itself stood still is not the receiver's
/// silence.
#[test]
fn a_sender_that_stood_still_stops_nothing() {
    for near in [true, false] {
        let mut run = Run::new(KeepAlive::Stop, Port::Reporting);
        run.world.near = near;
        run.seconds(60);
        run.world.now += 600 * S;
        run.world.found = run.world.now;
        let now = run.world.now;
        run.streams[0].judge.stood_still(now);
        assert_eq!(run.until(true, HOUR), None);
    }
}

#[test]
fn watching_only_never_stops() {
    let mut run = Run::new(KeepAlive::Watch, Port::Reporting);
    run.seconds(30);
    run.close();
    run.seconds(10);
    assert_eq!(run.state(), KeepAliveState::MachineOnly);
    run.world.on = false;
    assert_eq!(run.seconds(HOUR), KeepAliveState::Unheard);
    assert_eq!(run.streams[0].judge.stops(), 0);
    assert_eq!(run.streams[0].sending, Sending::All);
}
