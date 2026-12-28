// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A clock that follows by address ([`crate::ptp_unicast`]), over a
//! simulated network with a way of its own to each server.

use std::collections::BTreeMap;
use std::net::IpAddr;

use anyway_stream_proto::ptp::signaling::{self, Tlv};

use super::*;
use crate::ptp_unicast::{Service, UnicastState, UnicastTable};

mod ways;

const S: i64 = 1_000_000_000;
const CLIENT: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 9);
const FIRST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
const SECOND: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 2);
const STRANGER: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 5);

const SERVICES: [u8; 3] = [ptp::ANNOUNCE, ptp::SYNC, ptp::DELAY_RESP];

/// A server by address, as a grandmaster of another make might be.
struct Server {
    at: Ipv4Addr,
    identity: PortIdentity,
    priority1: u8,
    epoch_s: i64,
    running: bool,
    leads: bool,
    /// The longest it grants.
    most_s: u32,
    /// The interval it grants, whatever is asked, by service.
    log: [Option<i8>; 3],
    /// Services it grants and does not send.
    mute: Vec<u8>,
    acknowledges: bool,
    /// By service: interval, until, next.
    contracts: [Option<(i64, i64, i64)>; 3],
    sequence: u16,
    path_ns: i64,
    /// The way back, where it is another.
    back_ns: Option<i64>,
    /// Its clock against the simulated one: a rate, and what is added.
    drift: f64,
    offset_ns: i64,
    /// It says that Delay_Reqs came up to this much later than they did.
    late_ns: i64,
    /// Services it refuses.
    refuse: Vec<u8>,
    /// Requests heard: when, for what, for whom.
    requests: Vec<(i64, u8, PortIdentity)>,
    cancels: Vec<(i64, u8)>,
    delay_reqs: Vec<(i64, u16)>,
}

impl Server {
    fn new(at: Ipv4Addr, last: u8, priority1: u8) -> Self {
        Server {
            at,
            identity: identity(last),
            priority1,
            epoch_s: 1_000,
            running: true,
            leads: true,
            most_s: 300,
            log: [None; 3],
            mute: Vec::new(),
            acknowledges: true,
            contracts: [None; 3],
            sequence: 0,
            path_ns: 300_000,
            back_ns: None,
            drift: 0.0,
            offset_ns: 0,
            late_ns: 0,
            refuse: Vec::new(),
            requests: Vec::new(),
            cancels: Vec::new(),
            delay_reqs: Vec::new(),
        }
    }

    fn header(&mut self, message_type: u8, flags: u16) -> Header {
        self.sequence = self.sequence.wrapping_add(1);
        Header {
            message_type,
            domain: 0,
            flags: flags | ptp::FLAG_UNICAST,
            correction: 0,
            source: self.identity,
            sequence_id: self.sequence,
            // As IEEE 1588-2019 Table 42 has it for unicast messages.
            log_interval: 0x7f,
        }
    }

    fn time(&self, now: i64) -> i64 {
        self.epoch_s * S + now + self.offset_ns + (now as f64 * self.drift) as i64
    }

    fn announce(&self) -> Message {
        Message::Announce(Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: self.priority1,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: self.identity.clock,
            steps_removed: 0,
            time_source: 0x20,
        })
    }

    /// Starts again: knows of no contract.
    fn restart(&mut self) {
        self.contracts = [None; 3];
        self.running = true;
    }

    fn hear(&mut self, bytes: &[u8], at: i64) -> Vec<Vec<u8>> {
        let (header, message) = ptp::parse(bytes).unwrap();
        assert_ne!(header.flags & ptp::FLAG_UNICAST, 0, "the unicast flag");
        if let Message::DelayReq { .. } = message {
            self.delay_reqs.push((at, header.sequence_id));
            if self.contracts[2].is_none() || self.mute.contains(&ptp::DELAY_RESP) {
                return Vec::new();
            }
            let reply = Header {
                sequence_id: header.sequence_id,
                ..self.header(ptp::DELAY_RESP, 0)
            };
            let message = Message::DelayResp {
                receive_ns: self.time(at)
                    + i64::from(header.sequence_id.wrapping_mul(40_503)) * self.late_ns / 65_536,
                requesting: header.source,
            };
            return vec![ptp::write(&reply, &message).unwrap()];
        }
        let message = signaling::parse(bytes).unwrap();
        let mut out = Vec::new();
        for tlv in message.tlvs() {
            match tlv.unwrap() {
                Tlv::Request {
                    message_type,
                    log_interval,
                    duration_s,
                } => {
                    self.requests.push((at, message_type, message.target));
                    if !signaling::is_for(message.target, self.identity) {
                        continue;
                    }
                    let n = SERVICES.iter().position(|&s| s == message_type).unwrap();
                    let log = self.log[n].unwrap_or(log_interval);
                    let duration_s = if self.leads && !self.refuse.contains(&message_type) {
                        duration_s.min(self.most_s)
                    } else {
                        0
                    };
                    if duration_s > 0 {
                        let interval = log_interval_ns(log);
                        self.contracts[n] = Some((interval, at + i64::from(duration_s) * S, at));
                    }
                    let grant = Tlv::Grant {
                        message_type,
                        log_interval: log,
                        duration_s,
                        renewal_invited: true,
                    };
                    let header = self.header(ptp::SIGNALING, 0);
                    out.push(signaling::write(&header, message.header.source, &[grant]).unwrap());
                }
                Tlv::Cancel { message_type, .. } => {
                    self.cancels.push((at, message_type));
                    let n = SERVICES.iter().position(|&s| s == message_type).unwrap();
                    self.contracts[n] = None;
                    if self.acknowledges {
                        let ack = Tlv::AcknowledgeCancel {
                            message_type,
                            maintain_request: false,
                            maintain_grant: false,
                        };
                        let header = self.header(ptp::SIGNALING, 0);
                        out.push(signaling::write(&header, message.header.source, &[ack]).unwrap());
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn poll(&mut self, now: i64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (n, kind) in SERVICES.into_iter().enumerate().take(2) {
            let Some((interval, until, next)) = self.contracts[n] else {
                continue;
            };
            if now >= until {
                self.contracts[n] = None;
                continue;
            }
            if now < next || !self.leads || self.mute.contains(&kind) {
                continue;
            }
            self.contracts[n] = Some((interval, until, next + interval));
            if kind == ptp::ANNOUNCE {
                let header = self.header(ptp::ANNOUNCE, FLAGS_ANNOUNCE);
                out.push(ptp::write(&header, &self.announce()).unwrap());
            } else {
                let sync = self.header(ptp::SYNC, ptp::FLAG_TWO_STEP);
                out.push(ptp::write(&sync, &Message::Sync { origin_ns: 0 }).unwrap());
                let follow_up = Header {
                    message_type: ptp::FOLLOW_UP,
                    flags: ptp::FLAG_UNICAST,
                    // As linuxptp 4.4 has it; it is not to be believed.
                    log_interval: 0,
                    ..sync
                };
                let message = Message::FollowUp {
                    precise_origin_ns: self.time(now),
                };
                out.push(ptp::write(&follow_up, &message).unwrap());
            }
        }
        out
    }
}

/// What is on its way: to the client (`None`) or a server, from where.
type Way = BTreeMap<(i64, u64), (Option<usize>, Ipv4Addr, Vec<u8>)>;

struct Routed {
    client: OrdinaryClock,
    /// Set while the client is up.
    up: bool,
    at: Ipv4Addr,
    servers: Vec<Server>,
    now: i64,
    way: Way,
    count: u64,
    /// One message in this many is lost.
    lossy: u64,
    /// The way changes by up to this much.
    wander_ns: u64,
    /// The address the first server's messages seem to come from.
    masked: Option<Ipv4Addr>,
    seed: u64,
    /// Everything the client sent, with when.
    sent: Vec<(i64, Transmit)>,
}

impl Routed {
    fn new(servers: Vec<Server>) -> Self {
        let table: Vec<IpAddr> = servers.iter().map(|s| IpAddr::V4(s.at)).collect();
        Routed::with(servers, config_for(&table))
    }

    fn with(servers: Vec<Server>, config: ClockConfig) -> Self {
        let mut client = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
        client.set_port_addresses(CLIENT, None);
        client.set_subnets(vec![(CLIENT, Ipv4Addr::new(255, 255, 255, 0))]);
        Routed {
            client,
            up: true,
            at: CLIENT,
            servers,
            now: 0,
            way: Way::new(),
            count: 0,
            lossy: 0,
            wander_ns: 0,
            masked: None,
            seed: 0x1234_5678_9abc_def1,
            sent: Vec::new(),
        }
    }

    fn random(&mut self, n: u64) -> u64 {
        self.seed ^= self.seed >> 12;
        self.seed ^= self.seed << 25;
        self.seed ^= self.seed >> 27;
        self.seed.wrapping_mul(0x2545_f491_4f6c_dd1d) % n.max(1)
    }

    fn carry(&mut self, at: i64, to: Option<usize>, from: Ipv4Addr, bytes: Vec<u8>) {
        if self.lossy > 0 && self.random(self.lossy) == 0 {
            return;
        }
        let wander = self.random(self.wander_ns + 1) as i64;
        self.count += 1;
        self.way
            .insert((at + wander, self.count), (to, from, bytes));
    }

    fn client_sends(&mut self, transmits: Vec<Transmit>, at: i64) {
        for transmit in transmits {
            let to = transmit.to.expect("never to a group");
            if let Some(report) = transmit.report {
                assert!(self.client.sent(report, at).is_empty());
            }
            let server = self
                .servers
                .iter()
                .position(|s| IpAddr::V4(s.at) == to.ip());
            let path = server.map_or(0, |n| self.servers[n].path_ns);
            let bytes = transmit.bytes.clone();
            self.sent.push((at, transmit));
            if server.is_some() {
                self.carry(at + path, server, self.at, bytes);
            }
        }
    }

    fn run(&mut self, seconds: f64) {
        let until = self.now + (seconds * 1e9) as i64;
        self.run_until(until, |_| false);
    }

    /// Runs to `until`, or until `done`: gives when.
    fn run_until(&mut self, until: i64, done: impl Fn(&Routed) -> bool) -> Option<i64> {
        while self.now < until {
            while self
                .way
                .first_key_value()
                .is_some_and(|((at, _), _)| *at <= self.now)
            {
                let ((at, _), (to, from, bytes)) = self.way.pop_first().unwrap();
                match to {
                    None if self.up => {
                        let replies = self.client.handle_message_from(&bytes, at, Some(from));
                        self.client_sends(replies, at);
                    }
                    None => {}
                    Some(n) if self.servers[n].running => {
                        let path = self.servers[n].back_ns.unwrap_or(self.servers[n].path_ns);
                        for reply in self.servers[n].hear(&bytes, at) {
                            let from = self.masked.filter(|_| n == 0).unwrap_or(self.servers[n].at);
                            self.carry(at + path, None, from, reply);
                        }
                    }
                    Some(_) => {}
                }
            }
            for n in 0..self.servers.len() {
                if !self.servers[n].running {
                    continue;
                }
                let path = self.servers[n].back_ns.unwrap_or(self.servers[n].path_ns);
                for bytes in self.servers[n].poll(self.now) {
                    let from = self.masked.filter(|_| n == 0).unwrap_or(self.servers[n].at);
                    self.carry(self.now + path, None, from, bytes);
                }
            }
            if self.up {
                let due = self.client.poll(self.now);
                self.client_sends(due, self.now);
            }
            if done(self) {
                return Some(self.now);
            }
            self.now += TICK_NS;
        }
        None
    }

    fn follows(&self, n: usize) -> bool {
        self.client.status().locked()
            && self.client.status().grandmaster() == Some(self.servers[n].identity.clock)
    }

    /// Runs until locked to server `n`, for `within` seconds at most: how
    /// long it took.
    fn locks_to(&mut self, n: usize, within: f64) -> f64 {
        let from = self.now;
        let until = from + (within * 1e9) as i64;
        match self.run_until(until, |net| net.follows(n)) {
            Some(at) => (at - from) as f64 / 1e9,
            None => panic!(
                "not locked to server {n} within {within} s: {:?}, {:#?}",
                self.client.status().role,
                self.states()
            ),
        }
    }

    fn off_by(&self, n: usize) -> i64 {
        let given = self.client.clock().expect("a time").ptp_ns(self.now);
        given - self.servers[n].time(self.now)
    }

    fn states(&self) -> Vec<String> {
        let status = self.client.unicast_status(self.now).unwrap();
        status
            .leaders
            .into_iter()
            .flatten()
            .map(|m| m.to_string())
            .collect()
    }

    fn state(&self, n: usize) -> UnicastState {
        self.client.unicast_status(self.now).unwrap().leaders[n]
            .unwrap()
            .state
    }

    /// Puts a message in the client's hands.
    fn hand(&mut self, bytes: &[u8], from: Ipv4Addr) -> Vec<Transmit> {
        self.client.handle_message_from(bytes, self.now, Some(from))
    }
}

fn config_for(table: &[IpAddr]) -> ClockConfig {
    ClockConfig {
        unicast_leaders: UnicastTable::new(table).unwrap(),
        ..config(9, false, 0)
    }
}

fn one() -> Routed {
    Routed::new(vec![Server::new(FIRST, 1, 128)])
}

fn two() -> Routed {
    let mut second = Server::new(SECOND, 2, 200);
    second.epoch_s = 1_000;
    Routed::new(vec![Server::new(FIRST, 1, 128), second])
}

#[test]
fn a_clock_is_asked_followed_and_asked_again_before_its_grant_is_over() {
    let mut net = one();
    let took = net.locks_to(0, 6.0);
    assert!(took < 4.0, "locked after {took} s");
    net.run(1_000.0);
    assert!(net.follows(0));
    assert_eq!(net.client.status().generation, 0);
    assert!(net.off_by(0).abs() < 1_000, "off by {} ns", net.off_by(0));
    let requests = &net.servers[0].requests;
    // The first for whoever is there, and for Announces alone.
    assert_eq!(
        requests[0],
        (requests[0].0, ptp::ANNOUNCE, PortIdentity::ALL)
    );
    assert!(requests[1].0 > requests[0].0 + S);
    // Then each service every 150 s, half of the 300 s granted, by name.
    for service in SERVICES {
        let of: Vec<_> = requests.iter().filter(|r| r.1 == service).collect();
        assert_eq!(of.len(), 1 + 1_000 / 150, "{service}: {of:?}");
        for pair in of.windows(2) {
            let gap = pair[1].0 - pair[0].0;
            assert!((149 * S..=151 * S).contains(&gap), "{gap}");
            assert_eq!(pair[1].2, net.servers[0].identity);
        }
    }
    let status = net.client.unicast_status(net.now).unwrap();
    assert_eq!(status.silences, 0);
    assert_eq!(status.not_granted, 0);
    let UnicastState::Followed {
        granted_s, too_far, ..
    } = net.state(0)
    else {
        panic!("{:?}", net.states());
    };
    assert!(granted_s.is_some_and(|s| (150..300).contains(&s)));
    assert!(!too_far);
}

/// IEEE 1588-2019 16.1.1 and Table 42: no Delay_Req before its answers are
/// granted; then at least 90 % of them within 30 % of the interval, and
/// their mean at least 90 % of it.
#[test]
fn delay_reqs_go_only_under_a_grant_and_at_its_interval() {
    let mut net = one();
    net.servers[0].log[2] = Some(1);
    net.run(600.0);
    let granted = net.servers[0]
        .requests
        .iter()
        .find(|r| r.1 == ptp::DELAY_RESP)
        .unwrap()
        .0;
    let times: Vec<i64> = net.servers[0].delay_reqs.iter().map(|d| d.0).collect();
    assert!(times[0] > granted);
    let gaps: Vec<i64> = times.windows(2).map(|w| w[1] - w[0]).collect();
    let near = gaps
        .iter()
        .filter(|&&gap| (1_400_000_000..=2_600_000_000).contains(&gap))
        .count();
    assert!(near * 10 >= gaps.len() * 9, "{near} of {}", gaps.len());
    let mean = gaps.iter().sum::<i64>() / gaps.len() as i64;
    assert!((1_800_000_000..=2_200_000_000).contains(&mean), "{mean}");
    // Numbered one by one.
    for pair in net.servers[0].delay_reqs.windows(2) {
        assert_eq!(pair[1].1, pair[0].1.wrapping_add(1));
    }

    // Without a grant for the answers, none goes and no lock is claimed.
    let mut net = one();
    net.servers[0].mute = vec![ptp::DELAY_RESP];
    net.run(30.0);
    assert!(!net.client.status().locked());
    assert_eq!(net.state(0), UnicastState::Silent(Service::DelayResp));
}

/// The second reader's first fault: a server started again knows of no
/// grant, and a 300 s grant is not waited out.
#[test]
fn a_server_started_again_is_asked_again_as_soon_as_it_falls_silent() {
    let mut net = one();
    net.locks_to(0, 6.0);
    net.run(20.0);
    let restarted = net.now;
    net.servers[0].restart();
    // Its Syncs are missed after 2 s, and asked for again.
    net.run(3.0);
    let asked = net.servers[0]
        .requests
        .iter()
        .find(|r| r.0 > restarted)
        .expect("asked again");
    assert!(
        asked.0 - restarted < 2_300_000_000,
        "{}",
        asked.0 - restarted
    );
    assert_eq!(asked.2, net.servers[0].identity);
    assert!(net.follows(0));
    // It never lost its clock.
    net.run(30.0);
    assert!(net.follows(0));
    assert_eq!(net.client.status().generation, 0);

    // Away for 20 s: back within 4 s of its return, and the way it is
    // asked meanwhile is bounded.
    net.servers[0].running = false;
    let before = net.sent.len();
    net.run(20.0);
    assert!(!net.client.status().locked());
    // By now for whichever clock may be there.
    let last = net.sent.iter().rfind(|(_, t)| t.report.is_none()).unwrap();
    assert_eq!(
        signaling::parse(&last.1.bytes).unwrap().target,
        PortIdentity::ALL
    );
    assert!(matches!(
        net.state(0),
        UnicastState::NoAnswer { for_s: 10.. }
    ));
    let asked = net.sent[before..]
        .iter()
        .filter(|(_, t)| t.bytes[0] & 0x0f == ptp::SIGNALING)
        .count();
    assert!(asked <= 20, "{asked} messages in 20 s");
    net.servers[0].restart();
    let took = net.locks_to(0, 12.0);
    assert!(took < 8.0, "{took} s");
}

#[test]
fn the_better_of_two_is_followed_and_the_other_takes_over() {
    let mut net = two();
    net.locks_to(0, 6.0);
    net.run(20.0);
    assert!(net.follows(0));
    assert_eq!(
        net.state(1),
        UnicastState::Announces {
            second_choice: true
        }
    );
    // The second is asked for Announces only.
    assert!(net.servers[1].requests.iter().all(|r| r.1 == ptp::ANNOUNCE));
    net.servers[0].running = false;
    let took = net.locks_to(1, 15.0);
    assert!(took < 9.5, "{took} s");
    // And back again, make before break: never without a time.
    net.run(20.0);
    net.servers[0].restart();
    let until = net.now + 30 * S;
    while net.now < until && !net.follows(0) {
        net.run(0.1);
        assert!(net.client.status().locked() || net.client.status().grandmaster().is_some());
    }
    net.locks_to(0, 5.0);
    net.run(5.0);
    // The second's Syncs were given back.
    assert!(net.servers[1].contracts[1].is_none());
    assert!(net.servers[1].contracts[2].is_none());
    assert!(net.servers[1].contracts[0].is_some());
}

/// A standby refuses until it leads, and is asked often while no clock is
/// followed.
#[test]
fn a_standby_that_refuses_is_found_soon_after_it_leads() {
    let mut net = two();
    net.servers[1].leads = false;
    net.locks_to(0, 6.0);
    net.run(60.0);
    assert_eq!(net.state(1), UnicastState::Refuses);
    // While another is followed: about every 16 s.
    let asked = net.servers[1].requests.len();
    assert!((3..=6).contains(&asked), "{asked}");
    net.servers[0].running = false;
    net.run(6.0);
    net.servers[1].leads = true;
    let took = net.locks_to(1, 12.0);
    assert!(took < 7.5, "{took} s");
}

#[test]
fn a_renewal_refused_leaves_what_was_granted() {
    let mut net = one();
    net.servers[0].most_s = 40;
    net.locks_to(0, 6.0);
    net.run(10.0);
    // It stops granting, but keeps sending what it granted.
    let kept = net.servers[0].contracts;
    net.servers[0].most_s = 0;
    net.run(15.0);
    assert!(net.servers[0].contracts[1].is_some() && kept[1].is_some());
    assert!(net.follows(0), "{:?}", net.states());
    net.run(20.0);
    assert_eq!(net.state(0), UnicastState::Refuses);
}

#[test]
fn lost_messages_are_ridden_out() {
    for seed in 1..=20u64 {
        let mut net = two();
        net.seed = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        net.lossy = 5;
        net.wander_ns = 200_000;
        for server in &mut net.servers {
            server.most_s = 20;
        }
        net.locks_to(0, 40.0);
        let mut without = 0;
        for _ in 0..600 {
            net.run(1.0);
            without += u32::from(!net.client.status().locked());
        }
        assert!(
            without <= 20,
            "seed {seed}: {without} s of 600 without a time"
        );
    }
}

/// The second reader's third fault: the port identity is no secret, so it
/// is worth nothing without the address.
#[test]
fn time_is_taken_from_the_address_given_only() {
    let mut net = one();
    net.locks_to(0, 6.0);
    net.run(10.0);
    let before = net.client.clock().unwrap().ptp_ns(net.now);
    let mut liar = Server::new(STRANGER, 1, 1);
    liar.epoch_s = 9_000;
    liar.contracts = [Some((S / 8, i64::MAX, 0)); 3];
    let from = net.now;
    while net.now < from + 5 * S {
        for bytes in liar.poll(net.now) {
            assert!(net.hand(&bytes, STRANGER).is_empty());
        }
        net.run(0.125);
    }
    assert!(net.follows(0));
    let moved = net.client.clock().unwrap().ptp_ns(net.now) - before - (net.now - from);
    assert!(moved.abs() < 10_000, "{moved}");
    let status = net.client.unicast_status(net.now).unwrap();
    assert!(status.from_strangers > 80);
    let leader = status.leaders[0].unwrap();
    assert_eq!(leader.elsewhere, Some(IpAddr::V4(STRANGER)));
    assert!(leader.to_string().contains("203.0.113.5"), "{leader}");

    // The whole way masked, as by a router that puts its own address in:
    // no lock, and it says why.
    let mut net = one();
    net.run(4.0);
    net.masked = Some(STRANGER);
    net.run(20.0);
    assert!(!net.client.status().locked());
    let leader = net.client.unicast_status(net.now).unwrap().leaders[0].unwrap();
    assert_eq!(leader.elsewhere, Some(IpAddr::V4(STRANGER)));
}

#[test]
fn from_the_address_given_only_what_was_granted_is_heard() {
    let mut net = one();
    net.locks_to(0, 6.0);
    // Another identity at the same address, unasked.
    let mut other = Server::new(FIRST, 7, 1);
    other.contracts = [Some((S / 8, i64::MAX, 0)); 3];
    let from = net.now;
    while net.now < from + 3 * S {
        for bytes in other.poll(net.now) {
            net.hand(&bytes, FIRST);
        }
        net.run(0.125);
    }
    assert!(net.follows(0));
    assert!(net.client.unicast_status(net.now).unwrap().not_granted > 20);
    // A grant nobody asked for changes nothing.
    let unasked = Tlv::Grant {
        message_type: ptp::ANNOUNCE,
        log_interval: 0,
        duration_s: 1_000,
        renewal_invited: true,
    };
    let header = other.header(ptp::SIGNALING, 0);
    let bytes = signaling::write(&header, identity(9), &[unasked]).unwrap();
    let grants = net.client.unicast_status(net.now).unwrap().grants;
    net.hand(&bytes, FIRST);
    assert_eq!(net.client.unicast_status(net.now).unwrap().grants, grants);
    net.run(5.0);
    assert!(net.follows(0));
}

#[test]
fn a_clock_replaced_at_its_address_is_followed_under_its_new_identity() {
    let mut net = one();
    net.locks_to(0, 6.0);
    net.run(10.0);
    net.servers[0].restart();
    net.servers[0].identity = identity(5);
    let took = net.locks_to(0, 15.0);
    assert!(took < 11.0, "{took} s");
}

#[test]
fn a_clock_that_withdraws_its_time_is_left_for_another() {
    let mut net = two();
    net.locks_to(0, 6.0);
    net.run(10.0);
    let server = &mut net.servers[0];
    server.leads = false;
    server.contracts = [None; 3];
    let cancels: Vec<Tlv<'_>> = SERVICES
        .iter()
        .map(|&message_type| Tlv::Cancel {
            message_type,
            maintain_request: false,
            maintain_grant: false,
        })
        .collect();
    let header = server.header(ptp::SIGNALING, 0);
    let bytes = signaling::write(&header, identity(9), &cancels).unwrap();
    let replies = net.hand(&bytes, FIRST);
    // One answer, each acknowledged, in their order (16.1.3.5).
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].to.unwrap().ip(), IpAddr::V4(FIRST));
    let answer = signaling::parse(&replies[0].bytes).unwrap();
    let acknowledged: Vec<u8> = answer
        .tlvs()
        .map(|tlv| match tlv.unwrap() {
            Tlv::AcknowledgeCancel {
                message_type,
                maintain_request: false,
                maintain_grant: false,
            } => message_type,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(acknowledged, SERVICES);
    assert_eq!(net.state(0), UnicastState::Withdrew);
    // The other is there and qualified: no time-out is waited for.
    let took = net.locks_to(1, 6.0);
    assert!(took < 4.0, "{took} s");
}

/// 16.1.3.1: a cancel of what was never granted is acknowledged and does
/// nothing; one that maintains the grant leaves it.
#[test]
fn a_cancel_that_cancels_nothing_changes_nothing() {
    let mut net = one();
    net.locks_to(0, 6.0);
    let maintained = [ptp::SYNC, ptp::PDELAY_RESP].map(|message_type| Tlv::Cancel {
        message_type,
        maintain_request: true,
        maintain_grant: true,
    });
    let header = net.servers[0].header(ptp::SIGNALING, 0);
    let bytes = signaling::write(&header, identity(9), &maintained).unwrap();
    let replies = net.hand(&bytes, FIRST);
    let answer: Vec<_> = signaling::parse(&replies[0].bytes)
        .unwrap()
        .tlvs()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        answer,
        [(ptp::SYNC, true), (ptp::PDELAY_RESP, false)].map(|(message_type, maintain_grant)| {
            Tlv::AcknowledgeCancel {
                message_type,
                maintain_request: false,
                maintain_grant,
            }
        })
    );
    net.run(10.0);
    assert!(net.follows(0));
    // One not for this clock is not acted on, nor one from elsewhere.
    let cancel = [Tlv::Cancel {
        message_type: ptp::SYNC,
        maintain_request: false,
        maintain_grant: false,
    }];
    let bytes = signaling::write(&header, identity(8), &cancel).unwrap();
    assert!(net.hand(&bytes, FIRST).is_empty());
    let bytes = signaling::write(&header, identity(9), &cancel).unwrap();
    assert!(net.hand(&bytes, STRANGER).is_empty());
    assert!(matches!(net.state(0), UnicastState::Followed { .. }));
}

#[test]
fn an_interval_the_profile_does_not_allow_is_given_back() {
    let mut net = one();
    net.servers[0].log[0] = Some(7);
    net.run(10.0);
    assert_eq!(net.state(0), UnicastState::WrongInterval(7));
    assert!(net.servers[0].contracts[0].is_none());
    assert_eq!(net.servers[0].cancels[0].1, ptp::ANNOUNCE);
    // Allowed, though not what was asked: taken.
    let mut net = one();
    net.servers[0].log = [Some(1), Some(-4), Some(3)];
    net.locks_to(0, 20.0);
    net.run(100.0);
    assert!(net.follows(0));
}

#[test]
fn leaving_gives_everything_back_once() {
    let mut net = one();
    net.servers[0].acknowledges = false;
    net.locks_to(0, 6.0);
    let last = net.client.leave(net.now);
    assert_eq!(last.len(), 1);
    let bytes = &last[0].bytes;
    assert_eq!(signaling::parse(bytes).unwrap().tlvs().count(), 3);
    assert_eq!(net.servers[0].hear(bytes, net.now).len(), 0);
    assert_eq!(net.servers[0].contracts, [None; 3]);
    assert!(net.client.leave(net.now).is_empty());

    // A service no longer wanted is cancelled three times at most.
    let mut net = two();
    net.servers[1].acknowledges = false;
    net.servers[0].running = false;
    net.locks_to(1, 10.0);
    net.servers[0].restart();
    net.locks_to(0, 20.0);
    net.run(20.0);
    let cancels = &net.servers[1].cancels;
    assert_eq!(cancels.iter().filter(|c| c.1 == ptp::SYNC).count(), 3);
    assert!(cancels[2].0 - cancels[0].0 >= S);
}

/// The second reader's second fault: from beyond the link nobody but the
/// table is answered.
#[test]
fn management_is_answered_to_the_table_and_the_own_subnet_only() {
    use anyway_stream_proto::ptp::management::{self, action, id, Management};
    let mut net = one();
    net.locks_to(0, 6.0);
    let get = management::write(&Management {
        header: Header {
            message_type: ptp::MANAGEMENT,
            domain: 0,
            flags: 0,
            correction: 0,
            source: identity(3),
            sequence_id: 1,
            log_interval: 0x7f,
        },
        target: PortIdentity::ALL,
        starting_boundary_hops: 0,
        boundary_hops: 0,
        action: action::GET,
        tlv: management::Tlv::Management {
            id: id::DEFAULT_DATA_SET,
            data: &[],
        },
    })
    .unwrap();
    assert!(net.hand(&get, STRANGER).is_empty());
    assert!(net.client.handle_message(&get, net.now).is_empty());
    assert_eq!(net.client.status().management.ignored, 2);
    assert_eq!(net.hand(&get, Ipv4Addr::new(192, 0, 2, 77)).len(), 1);
    assert_eq!(net.hand(&get, FIRST).len(), 1);
    // Nor does any other message draw one: a request for time, a
    // Delay_Req, a Pdelay_Req, from anywhere.
    let ask = Tlv::Request {
        message_type: ptp::ANNOUNCE,
        log_interval: 0,
        duration_s: 300,
    };
    let header = Header {
        source: identity(3),
        ..net.servers[0].header(ptp::SIGNALING, 0)
    };
    let request = signaling::write(&header, PortIdentity::ALL, &[ask]).unwrap();
    let delay_req = ptp::write(&header, &Message::DelayReq { origin_ns: 0 }).unwrap();
    let pdelay_req = ptp::write(&header, &Message::PdelayReq { origin_ns: 0 }).unwrap();
    for bytes in [&request, &delay_req, &pdelay_req] {
        for from in [STRANGER, FIRST, Ipv4Addr::new(192, 0, 2, 77)] {
            assert!(net.hand(bytes, from).is_empty());
        }
    }
}

#[test]
fn a_clock_given_addresses_never_leads_and_never_hears_a_group() {
    let clock = OrdinaryClock::new(
        ClockConfig {
            unicast_leaders: UnicastTable::new(&[IpAddr::V4(FIRST)]).unwrap(),
            ..config(9, true, 1)
        },
        ClockModel::fixed(0, 0),
    );
    let mut net = one();
    net.client = clock;
    net.servers[0].running = false;
    for n in 0..60u16 {
        // A clock on the group, whose address is not known to be the
        // table's.
        let bytes = foreign_announce(4, 1, n);
        net.client.handle_message(&bytes, net.now);
        net.hand(&bytes, Ipv4Addr::new(192, 0, 2, 4));
        net.run(1.0);
    }
    assert_eq!(net.client.status().role, Role::Listening);
    assert_eq!(
        net.client.status().not_serving,
        Some(NotServing::FollowOnly)
    );
    assert!(net.sent.iter().all(|(_, t)| t.to.is_some()));
}

#[test]
fn two_addresses_of_one_clock_are_one_clock() {
    let mut second = Server::new(SECOND, 1, 128);
    second.sequence = 1_000;
    let mut net = Routed::new(vec![Server::new(FIRST, 1, 128), second]);
    net.locks_to(0, 6.0);
    net.run(30.0);
    assert_eq!(net.state(1), UnicastState::SameClockAs(IpAddr::V4(FIRST)));
    assert_eq!(net.client.status().leader_contested, 0);
    assert!(net.servers[1].requests.iter().all(|r| r.1 == ptp::ANNOUNCE));
    // The first way fails: the other is used, and the lock is kept or
    // soon won back.
    net.servers[0].running = false;
    net.run(12.0);
    assert!(net.follows(1), "{:?}", net.states());
    assert!(matches!(net.state(1), UnicastState::Followed { .. }));
}

#[test]
fn a_way_of_over_10_ms_is_said_and_no_time_taken() {
    let mut net = one();
    net.servers[0].path_ns = 15_000_000;
    net.run(20.0);
    assert!(!net.client.status().locked());
    assert!(
        matches!(net.state(0), UnicastState::Followed { too_far: true, .. }),
        "{:?}",
        net.states()
    );
    assert!(net.states()[0].contains("10 ms"));
}

#[test]
fn after_a_sleep_and_on_a_new_address_everything_is_asked_again() {
    let mut net = one();
    net.locks_to(0, 6.0);
    net.run(30.0);
    for change in 0..2 {
        let at = net.now;
        net.servers[0].contracts = [None; 3];
        if change == 0 {
            net.client.resumed(net.now, 500 * S);
        } else {
            net.client.address_changed(net.now);
        }
        net.run(0.5);
        let asked = net.servers[0].requests.iter().filter(|r| r.0 > at).count();
        assert_eq!(asked, 3);
        net.locks_to(0, 10.0);
        net.run(30.0);
    }
}

/// The states of a silent event port, as with a firewall.
#[test]
fn syncs_that_never_come_are_said_and_not_asked_for_without_end() {
    let mut net = one();
    net.servers[0].mute = vec![ptp::SYNC];
    net.run(120.0);
    assert_eq!(net.state(0), UnicastState::Silent(Service::Sync));
    assert!(net.states()[0].contains("319"), "{:?}", net.states());
    let asked = net.servers[0]
        .requests
        .iter()
        .filter(|r| r.1 == ptp::SYNC)
        .count();
    assert!((6..=16).contains(&asked), "{asked}");
}

/// ST 2059-2:2021 6.10.4, at that profile's rates.
#[test]
fn the_st_2059_2_profile_is_followed_by_address() {
    let config = ClockConfig {
        profile: PtpProfile::St2059_2,
        ..config_for(&[IpAddr::V4(FIRST)])
    };
    let mut net = Routed::with(vec![Server::new(FIRST, 1, 128)], config);
    let took = net.locks_to(0, 6.0);
    net.run(400.0);
    assert!(net.follows(0), "{took}");
    assert_eq!(net.client.status().generation, 0);
    assert_eq!(net.client.unicast_status(net.now).unwrap().silences, 0);
    let logs = [
        net.client.config.log_announce_interval(),
        net.client.config.log_sync_interval(),
        net.client.config.log_min_delay_req_interval(),
    ];
    for (contract, log) in net.servers[0].contracts.iter().zip(logs) {
        assert_eq!(contract.unwrap().0, log_interval_ns(log));
    }
}

#[test]
fn a_table_takes_one_machine_an_entry() {
    use crate::ptp_unicast::{UnicastAddressError as E, MAX_LEADERS};
    let v4 = |a, b, c, d| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
    let six: IpAddr = "2001:db8::1".parse().unwrap();
    assert_eq!(UnicastTable::new(&[six]), Err(E::Ipv6(six)));
    for ip in [v4(224, 0, 1, 129), v4(255, 255, 255, 255), v4(0, 0, 0, 0)] {
        assert_eq!(UnicastTable::new(&[ip]), Err(E::NotOneMachine(ip)));
    }
    let same = v4(192, 0, 2, 1);
    assert_eq!(UnicastTable::new(&[same, same]), Err(E::Twice(same)));
    let many: Vec<IpAddr> = (1..=9).map(|n| v4(192, 0, 2, n)).collect();
    assert!(UnicastTable::new(&many[..MAX_LEADERS]).is_ok());
    assert!(matches!(UnicastTable::new(&many), Err(E::TooMany { .. })));
    assert!(UnicastTable::default().is_empty());
}

/// Hours of loss, reordering, restarts of either side, changes of address
/// and of leader, for many seeds: a time whenever there was reason to have
/// one, never a wrong one, never a message to a group, and never a flood.
#[test]
fn long_random_runs() {
    let runs = std::env::var("ANYWAY_STREAM_UNICAST_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(3u64);
    for run in 1..=runs {
        random_run(run);
    }
}

fn random_run(run: u64) {
    let mut net = two();
    net.seed = run.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    net.wander_ns = 300_000;
    let mut calm_since = 0;
    let mut disturbed = 0;
    for _ in 0..3_600 {
        match net.random(40) {
            0 => {
                let n = net.random(2) as usize;
                net.servers[n].running = false;
                calm_since = net.now;
                disturbed += 1;
            }
            1 | 2 => {
                for server in &mut net.servers {
                    if !server.running {
                        server.restart();
                        calm_since = net.now;
                    }
                }
            }
            3 => {
                let n = net.random(2) as usize;
                net.servers[n].leads = !net.servers[n].leads;
                calm_since = net.now;
            }
            4 => {
                net.lossy = [0, 0, 20, 5, 3][net.random(5) as usize];
                calm_since = net.now;
            }
            5 => {
                let at = Ipv4Addr::new(192, 0, 2, 10 + net.random(200) as u8);
                net.at = at;
                net.client.address_changed(net.now);
                for server in &mut net.servers {
                    server.contracts = [None; 3];
                }
                calm_since = net.now;
            }
            6 => {
                // This side starts again, without a word.
                let config = ClockConfig {
                    identity: identity(10 + net.random(200) as u8),
                    ..config_for(&[IpAddr::V4(FIRST), IpAddr::V4(SECOND)])
                };
                net.client = OrdinaryClock::new(config, ClockModel::fixed(0, 0));
                for server in &mut net.servers {
                    server.contracts = [None; 3];
                }
                calm_since = net.now;
            }
            _ => {}
        }
        let before = net.sent.len();
        net.run(1.0);
        let signaling = net.sent[before..]
            .iter()
            .filter(|(_, t)| t.bytes[0] & 0x0f == ptp::SIGNALING)
            .count();
        assert!(signaling <= 12, "run {run}: {signaling} in a second");
        if net.client.status().locked() {
            let off = net.off_by(0);
            assert!(off.abs() < 1_000_000, "run {run}: off by {off} ns");
        }
        let there = net.servers.iter().any(|s| s.running && s.leads);
        if there && net.lossy == 0 && net.now - calm_since > 30 * S {
            assert!(
                net.client.status().locked(),
                "run {run} at {} s: {:?}",
                net.now / S,
                net.states()
            );
        }
    }
    assert!(disturbed > 20, "run {run}: {disturbed}");
}
