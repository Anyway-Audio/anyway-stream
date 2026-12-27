// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A clock that serves by address ([`crate::ptp_unicast::serve`]), and
//! clocks that follow it so, over a simulated network of two subnets with
//! a router between them, which counts a message's time to live.

use std::collections::BTreeMap;
use std::net::IpAddr;

use anyway_stream_proto::ptp::signaling::{self, Tlv};

use super::*;
use crate::ptp_unicast::serve::{
    FIRST_GRANT_S, MAX_NEW, NEIGHBOUR_GRANT_S, REPLY_RATE_ALL, REPLY_RATE_SOURCE,
};
use crate::ptp_unicast::{UnicastClients, UnicastServing, UnicastState, UnicastTable, MAX_CLIENTS};

const S: i64 = 1_000_000_000;
const MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
/// The servers' subnet.
const SERVER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const STANDBY: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
/// Beyond the router.
const FAR: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 9);
/// Octets of IPv4 and UDP before a message.
const BELOW: usize = 28;

struct Node {
    at: Ipv4Addr,
    clock: OrdinaryClock,
    up: bool,
}

struct Routed {
    nodes: Vec<Node>,
    now: i64,
    way: BTreeMap<(i64, u64), (usize, Ipv4Addr, Vec<u8>)>,
    count: u64,
    lossy: u64,
    seed: u64,
    /// What node 0 sent to the group, and to each address: octets, with
    /// IPv4 and UDP.
    to_group: Vec<(i64, Vec<u8>)>,
    to_one: BTreeMap<Ipv4Addr, (u64, u64)>,
    /// Messages that died at the router.
    expired: u64,
}

fn same_subnet(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    a.octets()[..3] == b.octets()[..3]
}

impl Routed {
    fn new(nodes: Vec<(Ipv4Addr, ClockConfig, i64)>) -> Self {
        let nodes = nodes
            .into_iter()
            .map(|(at, config, epoch_s)| {
                let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, epoch_s * S));
                clock.set_port_addresses(at, None);
                clock.set_subnets(vec![(at, MASK)]);
                Node {
                    at,
                    clock,
                    up: true,
                }
            })
            .collect();
        Routed {
            nodes,
            now: 0,
            way: BTreeMap::new(),
            count: 0,
            lossy: 0,
            seed: 0x2545_f491_4f6c_dd1d,
            to_group: Vec::new(),
            to_one: BTreeMap::new(),
            expired: 0,
        }
    }

    fn random(&mut self, n: u64) -> u64 {
        self.seed ^= self.seed >> 12;
        self.seed ^= self.seed << 25;
        self.seed ^= self.seed >> 27;
        self.seed.wrapping_mul(0x2545_f491_4f6c_dd1d) % n.max(1)
    }

    fn send(&mut self, from: usize, transmits: Vec<Transmit>, at: i64) {
        let mut pending = transmits;
        while !pending.is_empty() {
            let mut next = Vec::new();
            for transmit in pending {
                let source = self.nodes[from].at;
                if from == 0 {
                    match transmit.to {
                        None => self.to_group.push((at, transmit.bytes.clone())),
                        Some(to) => {
                            let IpAddr::V4(ip) = to.ip() else {
                                unreachable!()
                            };
                            let sent = self.to_one.entry(ip).or_default();
                            sent.0 += 1;
                            sent.1 += (transmit.bytes.len() + BELOW) as u64;
                        }
                    }
                }
                if let Some(report) = transmit.report {
                    next.extend(self.nodes[from].clock.sent(report, at));
                }
                for n in 0..self.nodes.len() {
                    let there = self.nodes[n].at;
                    let near = same_subnet(source, there);
                    let reached = match transmit.to {
                        // The groups stay on their link.
                        None => near && n != from,
                        Some(to) if to.ip() == IpAddr::V4(there) => {
                            if !near && to.ttl() < 2 {
                                self.expired += 1;
                            }
                            near || to.ttl() > 1
                        }
                        Some(_) => false,
                    };
                    if reached && !(self.lossy > 0 && self.random(self.lossy) == 0) {
                        let path = if near { 80_000 } else { 400_000 };
                        self.count += 1;
                        self.way
                            .insert((at + path, self.count), (n, source, transmit.bytes.clone()));
                    }
                }
            }
            pending = next;
        }
    }

    fn run(&mut self, seconds: f64) {
        let until = self.now + (seconds * 1e9) as i64;
        while self.now < until {
            while self
                .way
                .first_key_value()
                .is_some_and(|((at, _), _)| *at <= self.now)
            {
                let ((at, _), (n, from, bytes)) = self.way.pop_first().unwrap();
                if self.nodes[n].up {
                    let replies = self.nodes[n]
                        .clock
                        .handle_message_from(&bytes, at, Some(from));
                    self.send(n, replies, at);
                }
            }
            for n in 0..self.nodes.len() {
                if self.nodes[n].up {
                    let due = self.nodes[n].clock.poll(self.now);
                    self.send(n, due, self.now);
                }
            }
            self.now += TICK_NS;
        }
    }

    /// Hands node 0 a message from `from`, and carries its answers. Gives
    /// how many octets went out for it, as answers.
    fn ask(&mut self, bytes: &[u8], from: Ipv4Addr) -> Vec<Transmit> {
        let replies = self.nodes[0]
            .clock
            .handle_message_from(bytes, self.now, Some(from));
        self.send(0, replies.clone(), self.now);
        replies
    }

    fn locked_to(&self, n: usize, server: usize) -> bool {
        let status = self.nodes[n].clock.status();
        status.locked() && status.grandmaster() == Some(self.nodes[server].clock.identity().clock)
    }

    fn off_by(&self, n: usize, server: usize) -> i64 {
        let time = |n: usize| {
            self.nodes[n]
                .clock
                .clock()
                .expect("a time")
                .ptp_ns(self.now)
        };
        time(n) - time(server)
    }

    fn serving(&self) -> UnicastServing {
        self.nodes[0].clock.unicast_serving(self.now).unwrap()
    }

    fn sent_to(&self, ip: Ipv4Addr) -> u64 {
        self.to_one.get(&ip).map_or(0, |sent| sent.1)
    }
}

fn server(last: u8, priority1: u8, listed: &[Ipv4Addr]) -> ClockConfig {
    let listed: Vec<IpAddr> = listed.iter().copied().map(IpAddr::V4).collect();
    ClockConfig {
        unicast_serve: true,
        unicast_clients: UnicastClients::new(&listed).unwrap(),
        ..config(last, true, priority1)
    }
}

fn client(last: u8, of: &[Ipv4Addr]) -> ClockConfig {
    let of: Vec<IpAddr> = of.iter().copied().map(IpAddr::V4).collect();
    ClockConfig {
        unicast_masters: UnicastTable::new(&of).unwrap(),
        sequence_seed: u64::from(last),
        ..config(last, false, 0)
    }
}

fn near(last: u8) -> Ipv4Addr {
    Ipv4Addr::new(192, 0, 2, last)
}

fn request(from: PortIdentity, wants: &[(u8, i8, u32)]) -> Vec<u8> {
    let tlvs: Vec<Tlv<'_>> = wants
        .iter()
        .map(|&(message_type, log_interval, duration_s)| Tlv::Request {
            message_type,
            log_interval,
            duration_s,
        })
        .collect();
    write(from, &tlvs)
}

fn write(from: PortIdentity, tlvs: &[Tlv<'_>]) -> Vec<u8> {
    let header = Header {
        message_type: ptp::SIGNALING,
        domain: 0,
        flags: ptp::FLAG_UNICAST,
        correction: 0,
        source: from,
        sequence_id: 1,
        log_interval: 0x7f,
    };
    signaling::write(&header, identity(1), tlvs).unwrap()
}

/// The same message, for whichever clock is there.
fn unnamed(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes[34..44].fill(0xff);
    bytes
}

/// The durations granted in an answer.
fn granted(replies: &[Transmit]) -> Vec<u32> {
    let [reply] = replies else {
        panic!("{} answers", replies.len());
    };
    signaling::parse(&reply.bytes)
        .unwrap()
        .tlvs()
        .map(|tlv| match tlv.unwrap() {
            Tlv::Grant { duration_s, .. } => duration_s,
            other => panic!("{other:?}"),
        })
        .collect()
}

const ALL: [(u8, i8, u32); 3] = [
    (ptp::ANNOUNCE, 0, 300),
    (ptp::SYNC, -3, 300),
    (ptp::DELAY_RESP, 0, 300),
];

/// A server that has led for a while.
fn leading(listed: &[Ipv4Addr], others: Vec<(Ipv4Addr, ClockConfig, i64)>) -> Routed {
    let mut nodes = vec![(SERVER, server(1, 100, listed), 1_000)];
    nodes.extend(others);
    let mut net = Routed::new(nodes);
    net.run(8.0);
    assert_eq!(net.nodes[0].clock.status().role, Role::Master);
    net
}

#[test]
fn a_clock_beyond_the_router_follows_when_it_is_listed() {
    let mut net = leading(&[FAR], vec![(FAR, client(9, &[SERVER]), 0)]);
    net.run(6.0);
    assert!(net.locked_to(1, 0), "{:?}", net.serving());
    net.run(1_000.0);
    assert!(net.locked_to(1, 0));
    assert!(net.off_by(1, 0).abs() < 1_000, "{}", net.off_by(1, 0));
    assert_eq!(net.nodes[1].clock.status().generation, 0);
    assert_eq!(net.expired, 0);
    let asked = net.nodes[1].clock.unicast_status(net.now).unwrap();
    assert_eq!((asked.silences, asked.not_granted), (0, 0));
    let serving = net.serving();
    assert_eq!((serving.clients, serving.new_clients), (1, 0));
    assert_eq!(serving.refused_full + serving.ignored_too_many, 0);

    // Not listed: no answer at all, whatever it asks.
    let mut net = leading(&[], vec![(FAR, client(9, &[SERVER]), 0)]);
    net.run(120.0);
    assert!(!net.nodes[1].clock.status().locked());
    assert_eq!(net.sent_to(FAR), 0);
    assert_eq!(net.to_one.len(), 0);
    assert!(net.serving().ignored_not_listed > 20);
    let state = net.nodes[1].clock.unicast_status(net.now).unwrap().masters[0]
        .unwrap()
        .state;
    assert!(matches!(state, UnicastState::NoAnswer { for_s: 100.. }));
}

#[test]
fn a_neighbour_is_served_without_being_listed_and_nothing_leaves_the_link() {
    let mut net = leading(&[], vec![(near(9), client(9, &[SERVER]), 0)]);
    net.run(1.0);
    assert_eq!(net.serving().new_clients, 1);
    net.run(4.0);
    assert!(net.locked_to(1, 0));
    net.run(300.0);
    assert!(net.locked_to(1, 0));
    assert_eq!(net.nodes[1].clock.status().generation, 0);
    let asked = net.nodes[1].clock.unicast_status(net.now).unwrap();
    assert_eq!(asked.silences, 0);
    // First 10 s, then what it asks.
    assert_eq!(net.serving().new_clients, 0);

    let mut net = leading(&[], vec![]);
    let from = identity(9);
    let replies = net.ask(&request(from, &ALL), near(9));
    assert_eq!(granted(&replies), [FIRST_GRANT_S; 3]);
    assert_eq!(replies[0].to.unwrap().ttl(), 1);
    net.run(4.0);
    assert_eq!(
        granted(&net.ask(&request(from, &ALL), near(9))),
        [NEIGHBOUR_GRANT_S; 3]
    );
    // A renewal never takes anything away (16.1.3).
    let less = [(ptp::SYNC, -3, 10)];
    assert_eq!(
        granted(&net.ask(&request(from, &less), near(9))),
        [NEIGHBOUR_GRANT_S]
    );
}

/// IEEE 1588-2019 13.3.2.8, Table 42, 7.3.7 and 16.1.1, as sent.
#[test]
fn each_client_has_its_own_messages_at_the_interval_granted() {
    let mut net = leading(&[], vec![]);
    let mut wire: BTreeMap<(Ipv4Addr, u8), Vec<(i64, u16)>> = BTreeMap::new();
    let clients = [(near(20), 0i8, -3i8), (near(21), 1, -1)];
    for (at, announce, sync) in clients {
        let wants = [(ptp::ANNOUNCE, announce, 300), (ptp::SYNC, sync, 300)];
        net.ask(&request(identity(at.octets()[3]), &wants), at);
    }
    net.run(4.0);
    for (at, announce, sync) in clients {
        let wants = [(ptp::ANNOUNCE, announce, 300), (ptp::SYNC, sync, 300)];
        net.ask(&request(identity(at.octets()[3]), &wants), at);
    }
    let until = net.now + 60 * S;
    while net.now < until {
        let mut pending = net.nodes[0].clock.poll(net.now);
        while let Some(transmit) = pending.pop() {
            if let Some(report) = transmit.report {
                pending.extend(net.nodes[0].clock.sent(report, net.now + 5_000));
            }
            let (header, message) = ptp::parse(&transmit.bytes).unwrap();
            let Some(to) = transmit.to else {
                assert_eq!(header.flags & ptp::FLAG_UNICAST, 0);
                continue;
            };
            assert_ne!(header.flags & ptp::FLAG_UNICAST, 0);
            assert_eq!(header.log_interval, 0x7f);
            match message {
                Message::Sync { origin_ns } => {
                    assert!(header.two_step());
                    assert_eq!(origin_ns, 0);
                }
                Message::FollowUp { precise_origin_ns } => {
                    let own = net.nodes[0].clock.clock().unwrap();
                    assert_eq!(precise_origin_ns, own.ptp_ns(net.now + 5_000));
                }
                Message::Announce(said) => {
                    assert_eq!(said, net.nodes[0].clock.own_announce());
                    assert_ne!(header.flags & FLAG_PTP_TIMESCALE, 0);
                }
                other => panic!("{other:?}"),
            }
            let IpAddr::V4(ip) = to.ip() else {
                unreachable!()
            };
            wire.entry((ip, header.message_type))
                .or_default()
                .push((net.now, header.sequence_id));
        }
        net.now += TICK_NS;
    }
    for (at, announce, sync) in clients {
        assert_eq!(wire[&(at, ptp::SYNC)], wire[&(at, ptp::FOLLOW_UP)]);
        for (kind, log) in [(ptp::ANNOUNCE, announce), (ptp::SYNC, sync)] {
            let sent = &wire[&(at, kind)];
            let interval = log_interval_ns(log);
            assert!((sent.len() as i64 - 60 * S / interval).abs() <= 1);
            for pair in sent.windows(2) {
                assert_eq!(pair[1].1, pair[0].1.wrapping_add(1));
                let gap = pair[1].0 - pair[0].0;
                assert!((gap - interval).abs() <= interval * 3 / 10, "{gap}");
            }
        }
    }
}

#[test]
fn a_clock_that_does_not_lead_refuses_and_one_that_stops_withdraws() {
    // Two servers on a link: the better one leads, by multicast as ever.
    let mut net = Routed::new(vec![
        (SERVER, server(1, 100, &[FAR]), 1_000),
        (STANDBY, server(2, 110, &[FAR]), 1_000),
        (FAR, client(9, &[SERVER, STANDBY]), 0),
    ]);
    net.run(40.0);
    assert!(net.locked_to(2, 0));
    let refused = |net: &Routed, n: usize| {
        let serving = net.nodes[n].clock.unicast_serving(net.now).unwrap();
        serving.refused_not_leading
    };
    assert!(refused(&net, 1) > 0);

    // The first is told to stand back: it withdraws, and the other grants.
    net.nodes[0].clock.set_priority1(200, net.now);
    let from = net.now;
    let mut without = 0;
    while !net.locked_to(2, 1) {
        net.run(0.1);
        without += u32::from(!net.nodes[2].clock.status().locked());
        assert!(net.now - from < 25 * S, "{:?}", net.nodes[2].clock.status());
    }
    assert!(without < 130, "{without} tenths of a second without a time");
    assert_eq!(net.serving().clients, 0);
    // The clocks carried one time over; so did the client.
    net.run(10.0);
    assert!(net.locked_to(2, 1));

    // The leader dies: the standby leads and serves.
    net.nodes[1].up = false;
    let from = net.now;
    while !net.locked_to(2, 0) {
        net.run(0.1);
        assert!(net.now - from < 25 * S);
    }
    let took = (net.now - from) as f64 / 1e9;
    assert!(took < 16.0, "{took} s");
}

#[test]
fn a_withdrawal_is_sent_three_times_at_most_and_no_more_time_with_it() {
    let mut net = leading(&[], vec![]);
    net.ask(&request(identity(9), &ALL), near(9));
    net.run(1.0);
    // A better clock appears on the link.
    for n in 0..3 {
        let bytes = foreign_announce(4, 1, n);
        net.nodes[0]
            .clock
            .handle_message_from(&bytes, net.now, Some(near(4)));
        net.run(1.0);
    }
    assert_ne!(net.nodes[0].clock.status().role, Role::Master);
    let mut cancels = Vec::new();
    for _ in 0..1_000 {
        for transmit in net.nodes[0].clock.poll(net.now) {
            if transmit.to.is_none() {
                continue;
            }
            let message = signaling::parse(&transmit.bytes).expect("no Sync, no Announce");
            cancels.push(net.now);
            assert!(message.tlvs().all(|tlv| matches!(
                tlv,
                Ok(Tlv::Cancel {
                    maintain_grant: false,
                    ..
                })
            )));
        }
        net.now += TICK_NS;
    }
    assert!((1..=3).contains(&cancels.len()), "{cancels:?}");
}

#[test]
fn what_is_not_offered_is_refused_and_cancels_are_acknowledged() {
    let mut net = leading(&[], vec![]);
    let from = identity(9);
    for (kind, log, duration_s) in [
        (ptp::PDELAY_RESP, 0, 300),
        (ptp::FOLLOW_UP, 0, 300),
        (ptp::SYNC, -7, 300),
        (ptp::SYNC, 2, 300),
        (ptp::ANNOUNCE, -1, 300),
        (ptp::ANNOUNCE, 5, 300),
        (ptp::DELAY_RESP, -4, 300),
        (ptp::SYNC, 0, 0),
    ] {
        let replies = net.ask(&request(from, &[(kind, log, duration_s)]), near(9));
        assert_eq!(granted(&replies), [0], "{kind} at {log}");
        net.run(1.0);
    }
    assert_eq!(net.serving().clients, 0);
    assert_eq!(net.serving().refused_not_offered, 8);

    net.ask(&request(from, &ALL), near(9));
    net.run(1.0);
    let cancel = |message_type, maintain_request| Tlv::Cancel {
        message_type,
        maintain_request,
        maintain_grant: true,
    };
    let bytes = write(
        from,
        &[
            cancel(ptp::SYNC, false),
            cancel(ptp::ANNOUNCE, true),
            cancel(ptp::PDELAY_RESP, true),
        ],
    );
    let replies = net.ask(&bytes, near(9));
    let answer: Vec<_> = signaling::parse(&replies[0].bytes)
        .unwrap()
        .tlvs()
        .map(Result::unwrap)
        .collect();
    let ack = |message_type, maintain_request| Tlv::AcknowledgeCancel {
        message_type,
        maintain_request,
        maintain_grant: false,
    };
    assert_eq!(
        answer,
        [
            ack(ptp::SYNC, false),
            ack(ptp::ANNOUNCE, true),
            ack(ptp::PDELAY_RESP, false)
        ]
    );
    // No Sync any more, and still the Announces.
    let due: Vec<u8> = (0..390)
        .flat_map(|_| {
            net.now += TICK_NS;
            net.nodes[0].clock.poll(net.now)
        })
        .filter(|t| t.to.is_some())
        .map(|t| t.bytes[0] & 0x0f)
        .collect();
    assert!((1..=3).contains(&due.len()), "{due:?}");
    assert!(due.iter().all(|&kind| kind == ptp::ANNOUNCE), "{due:?}");
}

/// "Multicast followers beside it see no change": the group hears the same
/// messages at the same moments, whoever is served by address.
#[test]
fn the_group_hears_the_same_with_and_without_clients() {
    let run = |clients: u8| {
        let mut nodes = vec![
            (SERVER, server(1, 100, &[FAR]), 1_000),
            (near(3), config(3, false, 0), 0),
        ];
        nodes.extend((0..clients).map(|n| (near(20 + n), client(20 + n, &[SERVER]), 0)));
        if clients > 0 {
            nodes.push((FAR, client(9, &[SERVER]), 0));
        }
        let mut net = Routed::new(nodes);
        net.run(120.0);
        assert!(net.locked_to(1, 0));
        for n in 2..net.nodes.len() {
            assert!(net.locked_to(n, 0), "client {n}: {:?}", net.serving());
        }
        net
    };
    let (alone, beside) = (run(0), run(15));
    assert!(alone.to_group.len() > 1_900);
    assert_eq!(alone.to_group, beside.to_group);
    assert_eq!(beside.serving().clients, 16);
    // And with serving off, the group hears that too.
    let mut off = Routed::new(vec![
        (SERVER, config(1, true, 100), 1_000),
        (near(3), config(3, false, 0), 0),
    ]);
    off.run(120.0);
    assert_eq!(alone.to_group, off.to_group);
}

/// Hybrid followers (a Delay_Req to the address, everything else from the
/// group) and management are answered as they were.
#[test]
fn hybrid_followers_and_management_are_answered_as_before() {
    let ask = |serves: bool| {
        let config = if serves {
            server(1, 100, &[])
        } else {
            config(1, true, 100)
        };
        let mut net = Routed::new(vec![(SERVER, config, 1_000)]);
        net.run(8.0);
        let header = Header {
            message_type: ptp::DELAY_REQ,
            domain: 0,
            flags: ptp::FLAG_UNICAST,
            correction: 77 << 16,
            source: identity(9),
            sequence_id: 5,
            log_interval: 0x7f,
        };
        let bytes = ptp::write(&header, &Message::DelayReq { origin_ns: 0 }).unwrap();
        [near(9), FAR].map(|from| {
            net.nodes[0]
                .clock
                .handle_message_from(&bytes, net.now, Some(from))
        })
    };
    let (before, now) = (ask(false), ask(true));
    assert_eq!(before, now);
    assert_eq!(now[0].len(), 1);
    assert_eq!(now[0][0].to, None);
}

#[test]
fn at_one_address_two_clients_and_a_restarted_one_finds_a_place() {
    let mut net = leading(&[], vec![]);
    let ask = |net: &mut Routed, last| {
        let replies = net.ask(&request(identity(last), &ALL), near(9));
        granted(&replies)[0]
    };
    assert_eq!(ask(&mut net, 10), FIRST_GRANT_S);
    net.run(4.0);
    assert_eq!(ask(&mut net, 10), NEIGHBOUR_GRANT_S);
    assert_eq!(ask(&mut net, 11), FIRST_GRANT_S);
    net.run(4.0);
    assert_eq!(ask(&mut net, 11), NEIGHBOUR_GRANT_S);
    // Both were heard just now.
    assert_eq!(ask(&mut net, 12), 0);
    assert_eq!(net.serving().refused_full, 3, "three services");
    net.run(9.0);
    // The first has not been heard for over 10 s.
    assert_eq!(ask(&mut net, 12), FIRST_GRANT_S);
    assert_eq!(net.serving().clients, 2);
}

/// Requests forged from every address of the link, each from a new
/// identity, 1000 a second for a minute: what goes out for them is
/// bounded, clients that were served keep their time, and a listed one
/// still finds its place.
#[test]
fn a_flood_of_forged_requests_costs_nobody_their_time() {
    let mut net = leading(
        &[FAR],
        vec![
            (near(9), client(9, &[SERVER]), 0),
            (FAR, client(8, &[SERVER]), 0),
        ],
    );
    net.nodes[2].up = false;
    net.run(30.0);
    assert!(net.locked_to(1, 0));
    let before: u64 = net.to_one.values().map(|sent| sent.1).sum();
    let served_before = net.sent_to(near(9));
    let (mut octets_in, mut answers) = (0, 0u64);
    let from = net.now;
    let seconds = 60;
    for n in 0..seconds * 200u64 {
        for _ in 0..5 {
            let last = 10 + net.random(240) as u8;
            let source = PortIdentity {
                clock: ClockIdentity((net.random(u64::MAX) | 1).to_be_bytes()),
                port: 1,
            };
            let bytes = request(source, &ALL);
            octets_in += (bytes.len() + BELOW) as u64;
            answers += net.ask(&bytes, near(last)).len() as u64;
            assert!(net.serving().new_clients <= MAX_NEW);
            assert!(net.serving().clients <= MAX_CLIENTS);
        }
        if n == 20 * 200 {
            net.nodes[2].up = true;
        }
        net.run(0.005);
        if n % 200 == 0 {
            assert!(net.locked_to(1, 0), "{n}: {:?}", net.serving());
        }
    }
    assert!(net.locked_to(2, 0), "the listed one: {:?}", net.serving());
    assert_eq!(net.nodes[1].clock.status().generation, 0);
    let served = net.sent_to(near(9)) - served_before + net.sent_to(FAR);
    let out: u64 = net.to_one.values().map(|sent| sent.1).sum::<u64>() - before - served;
    let ratio = out as f64 / octets_in as f64;
    println!(
        "forged on the link: {octets_in} octets in, {out} out in {seconds} s ({ratio:.2}), \
         {answers} answers"
    );
    let elapsed = (net.now - from) / S;
    assert!(answers as i64 <= REPLY_RATE_ALL * (elapsed + 2));
    // At most 16 machines' worth: 8 Syncs, 8 Follow_Ups and an Announce a
    // second each, and the answers.
    let machine = 8 * 2 * (44 + BELOW as u64) + 64 + BELOW as u64;
    let answered = REPLY_RATE_ALL as u64 * (44 + 36 + BELOW as u64);
    assert!(out <= (elapsed as u64 + 12) * (MAX_NEW as u64 * machine + answered));
    assert!(ratio < 0.5, "{ratio}");
}

/// The worst a single forged request can do, and what one from beyond the
/// link does: nothing.
#[test]
fn what_one_forged_request_makes_the_clock_send() {
    let mut net = leading(&[], vec![]);
    let bytes = request(identity(9), &ALL);
    net.ask(&bytes, near(77));
    net.run(400.0);
    let out = net.sent_to(near(77));
    let ratio = out as f64 / (bytes.len() + BELOW) as f64;
    println!("one forged request, by name: {out} octets, {ratio:.0} for one");
    assert!(out < 14_000, "{out}");
    // Who forges it from beyond the link has not seen this clock's name.
    let blind = unnamed(bytes.clone());
    assert_eq!(granted(&net.ask(&blind, near(79))), [FIRST_GRANT_S, 0, 0]);
    net.run(400.0);
    let out = net.sent_to(near(79));
    let ratio = out as f64 / (bytes.len() + BELOW) as f64;
    println!("one forged request, blind: {out} octets, {ratio:.1} for one");
    assert!(out < 1_300, "{out}");
    assert_eq!(net.serving().refused_unnamed, 2);
    for from in [
        FAR,
        // Nobody's, everybody's, and this clock's own.
        Ipv4Addr::new(192, 0, 2, 0),
        Ipv4Addr::new(192, 0, 2, 255),
        Ipv4Addr::BROADCAST,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::new(224, 0, 1, 129),
        Ipv4Addr::LOCALHOST,
    ] {
        for _ in 0..100 {
            assert!(net.ask(&bytes, from).is_empty(), "{from}");
        }
        assert_eq!(net.sent_to(from), 0);
    }
    assert!(net.nodes[0]
        .clock
        .handle_message(&bytes, net.now)
        .is_empty());
    // From one address, 4 answers a second.
    let answers: usize = (0..1_000)
        .map(|_| {
            net.run(0.01);
            net.ask(&request(identity(9), &[(ptp::SYNC, 7, 1)]), near(78))
                .len()
        })
        .sum();
    assert!(answers as i64 <= REPLY_RATE_SOURCE * 10 + 9, "{answers}");
}

/// Delay_Reqs of a client keep to the rate it was granted, whatever others
/// send.
#[test]
fn a_clients_delay_reqs_are_answered_at_the_rate_granted() {
    let mut net = leading(&[], vec![]);
    net.ask(
        &request(identity(9), &[(ptp::DELAY_RESP, -3, 300)]),
        near(9),
    );
    let ask = |source, sequence_id| {
        let header = Header {
            message_type: ptp::DELAY_REQ,
            domain: 0,
            flags: ptp::FLAG_UNICAST,
            correction: 0,
            source,
            sequence_id,
            log_interval: 0x7f,
        };
        ptp::write(&header, &Message::DelayReq { origin_ns: 0 }).unwrap()
    };
    let mut answered = 0;
    for n in 0..80u16 {
        // A flood that empties what all share.
        for m in 0..200u16 {
            let other = PortIdentity {
                clock: ClockIdentity((net.random(u64::MAX) | 1).to_be_bytes()),
                port: m,
            };
            net.nodes[0].clock.handle_message_from(
                &ask(other, m),
                net.now,
                Some(near(100 + (m % 100) as u8)),
            );
        }
        let replies = net.ask(&ask(identity(9), n), near(9));
        answered += replies.len();
        for reply in replies {
            let (header, message) = ptp::parse(&reply.bytes).unwrap();
            assert_eq!(reply.to.unwrap().ip(), IpAddr::V4(near(9)));
            assert_eq!(header.sequence_id, n);
            assert_eq!(header.log_interval, 0x7f);
            assert!(matches!(message, Message::DelayResp { requesting, .. }
                if requesting == identity(9)));
        }
        net.run(0.125);
    }
    assert!(answered >= 78, "{answered} of 80");
    // Four times as fast: not all.
    net.ask(
        &request(identity(9), &[(ptp::DELAY_RESP, -3, 300)]),
        near(9),
    );
    let refused = net.serving().delay_reqs_refused;
    let answered: usize = (0..320u16)
        .map(|n| {
            net.run(0.03);
            net.ask(&ask(identity(9), n), near(9)).len()
        })
        .sum();
    // Twice the rate, for the 9.6 s it took, and 8 at once.
    assert!((150..=165).contains(&answered), "{answered}");
    assert!(net.serving().delay_reqs_refused > refused);
}

#[test]
fn a_full_table_refuses_and_keeps_places_for_the_listed() {
    let listed: Vec<Ipv4Addr> = (1..=10).map(|n| Ipv4Addr::new(198, 51, 100, n)).collect();
    let mut net = leading(&listed, vec![]);
    // So many first grants at a time, each asked for again as a client
    // would.
    let all: Vec<u8> = (10..10 + (MAX_CLIENTS - 10) as u8).collect();
    for some in all.chunks(MAX_NEW) {
        for expected in [FIRST_GRANT_S, NEIGHBOUR_GRANT_S] {
            for &last in some {
                let replies = net.ask(&request(identity(last), &ALL), near(last));
                assert_eq!(granted(&replies), [expected; 3], "{last}");
            }
            net.run(3.1);
        }
    }
    assert_eq!(net.serving().clients, MAX_CLIENTS - 10);
    assert_eq!(
        granted(&net.ask(&request(identity(201), &ALL), near(201))),
        [0; 3]
    );
    for (n, at) in listed.iter().enumerate() {
        let replies = net.ask(&request(identity(210 + n as u8), &ALL), *at);
        assert_eq!(granted(&replies), [300; 3], "{at}");
        assert_eq!(replies[0].to.unwrap().ttl(), 64);
        net.run(0.1);
    }
    assert_eq!(net.serving().clients, MAX_CLIENTS);
}

/// The most that is granted.
const FAST: [(u8, i8, u32); 3] = [
    (ptp::ANNOUNCE, 0, 300),
    (ptp::SYNC, -4, 300),
    (ptp::DELAY_RESP, -3, 300),
];

/// The figures in `docs/trust-and-the-network.md`. Before, on 2026-12-26,
/// two messages brought a neighbour 377 kB, or 727 kB at 16 Syncs a second.
#[test]
fn what_forged_requests_in_one_name_bring_it() {
    let octets = |listed: &[Ipv4Addr], at: Ipv4Addr, messages: u32, wants: &[_]| {
        let mut net = leading(listed, vec![]);
        for _ in 0..messages {
            net.ask(&request(identity(9), wants), at);
            net.run(3.1);
        }
        net.run(400.0);
        net.sent_to(at)
    };
    for (messages, wants, most) in [
        (1, &ALL, 13_000),
        (1, &FAST, 25_000),
        (2, &ALL, 80_000),
        (2, &FAST, 155_000),
    ] {
        let out = octets(&[], near(77), messages, wants);
        println!("{messages} in a neighbour's name, 2^{}: {out}", wants[1].1);
        assert!(out < most && out > most * 9 / 10, "{out}, {most}");
    }
    for (wants, most) in [(&ALL, 380_000), (&FAST, 725_000)] {
        let out = octets(&[FAR], FAR, 1, wants);
        println!("1 in a listed one's name, 2^{}: {out}", wants[1].1);
        assert!(out < most && out > most * 9 / 10, "{out}, {most}");
    }
}

/// Who forges a neighbour's address from beyond the link does not know this
/// clock's name, however often it asks. Before, on 2026-12-26: the second
/// message brought 75 kB, or 144 kB at 16 Syncs a second.
#[test]
fn asking_again_without_the_name_brings_announces_only() {
    for wants in [&ALL, &FAST] {
        let mut net = leading(&[], vec![]);
        let blind = unnamed(request(identity(9), wants));
        for _ in 0..20 {
            let granted = granted(&net.ask(&blind, near(77)));
            assert_eq!(granted, [FIRST_GRANT_S, 0, 0]);
            net.run(6.0);
        }
        net.run(100.0);
        let out = net.sent_to(near(77));
        println!("20 blind messages in 120 s: {out} octets");
        // An Announce a second, and the answers.
        assert!(out < 130 * 92 + 20 * 108, "{out}");
    }
}

/// Nor does the name of a machine that is served help: what does not name
/// this clock brings no Sync and prolongs none. Before: 120 kB a message.
#[test]
fn a_blind_request_in_a_served_machines_name_prolongs_no_syncs() {
    let mut net = leading(&[], vec![]);
    for _ in 0..2 {
        net.ask(&request(identity(9), &FAST), near(77));
        net.run(4.0);
    }
    net.run(26.0);
    let before = net.sent_to(near(77));
    let blind = unnamed(request(identity(9), &FAST));
    for _ in 0..10 {
        assert_eq!(granted(&net.ask(&blind, near(77)))[1..], [0, 0]);
        net.run(50.0);
    }
    let out = net.sent_to(near(77)) - before;
    println!("10 blind messages in a served machine's name: {out} octets");
    // Half a minute of what was granted by name, and 500 s of Announces.
    assert!(out < 120_000, "{out}");
}

/// Forged from beyond the link, again and again, in more names than there are
/// first grants: a machine that names this clock takes the place of one that
/// never did. Before: a new neighbour was without a time for as long as it
/// went on.
#[test]
fn blind_requests_in_many_names_keep_no_neighbour_out() {
    for names in [16u8, 17, 40] {
        let mut net = leading(
            &[],
            vec![
                (near(200), client(200, &[SERVER]), 0),
                (near(201), client(201, &[SERVER]), 0),
            ],
        );
        net.nodes[1].up = false;
        net.run(60.0);
        assert!(net.locked_to(2, 0));
        let mut without = 0;
        for second in 0..100 {
            if second == 10 {
                net.nodes[1].up = true;
            }
            if second % 5 == 0 {
                for last in 10..10 + names {
                    net.ask(&unnamed(request(identity(last), &ALL)), near(last));
                }
            }
            net.run(1.0);
            assert!(net.serving().new_clients <= MAX_NEW);
            assert!(net.locked_to(2, 0), "the one served before");
            without += i32::from(second >= 10 && !net.locked_to(1, 0));
        }
        println!("{names} blind names: a new neighbour is {without} s without a time");
        assert!(without < 20, "{names} names: {without} s");
    }
}

/// Somebody on the link who asks again and again in many names: every place
/// not kept for a listed one is held, no more goes out than is stated, who
/// was served keeps its time, and a listed one finds its place.
#[test]
fn the_table_held_by_a_forger_costs_what_is_stated() {
    let mut net = leading(
        &[FAR],
        vec![
            (near(9), client(9, &[SERVER]), 0),
            (FAR, client(8, &[SERVER]), 0),
        ],
    );
    net.nodes[2].up = false;
    net.run(30.0);
    assert!(net.locked_to(1, 0));
    let names: Vec<u8> = (10..10 + MAX_CLIENTS as u8).collect();
    for some in names.chunks(MAX_NEW) {
        for _ in 0..2 {
            for &last in some {
                net.ask(&request(identity(last), &FAST), near(last));
            }
            net.run(3.1);
        }
    }
    // All but the listed one's, which was there for a moment.
    assert_eq!(net.serving().clients, MAX_CLIENTS);
    let sum = |net: &Routed| net.to_one.values().map(|sent| sent.1).sum::<u64>();
    let (before, from) = (sum(&net), net.now);
    for round in 0..10 {
        for &last in &names {
            net.ask(&request(identity(last), &FAST), near(last));
            net.run(0.1);
        }
        net.run(40.0);
        assert!(net.locked_to(1, 0), "{round}");
        if round == 5 {
            net.nodes[2].up = true;
        }
    }
    let second = (sum(&net) - before) / ((net.now - from) / S) as u64;
    println!("a full table: {second} octets a second");
    assert!((140_000..160_000).contains(&second), "{second}");
    assert!(net.locked_to(2, 0), "the listed one");
    assert_eq!(net.nodes[1].clock.status().generation, 0);
    // A minute after the last of it, only the two are served.
    net.run(61.0);
    assert_eq!(net.serving().clients, 2);
}

/// A listed client that starts again has another identity, and its old
/// grants still stand: it does not take the place of another listed one.
#[test]
fn a_listed_ones_place_is_not_taken_by_anothers_second_client() {
    let (a, b) = (
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(198, 51, 100, 2),
    );
    let mut net = leading(&[a, b], vec![]);
    for some in (10..72u8).collect::<Vec<_>>().chunks(MAX_NEW) {
        for _ in 0..2 {
            for &last in some {
                net.ask(&request(identity(last), &ALL), near(last));
            }
            net.run(3.1);
        }
    }
    assert_eq!(net.serving().clients, MAX_CLIENTS - 2);
    let ask = |net: &mut Routed, last, at| granted(&net.ask(&request(identity(last), &ALL), at));
    assert_eq!(ask(&mut net, 201, a), [300; 3]);
    assert_eq!(ask(&mut net, 202, a), [0; 3], "the last is b's");
    assert_eq!(ask(&mut net, 203, b), [300; 3]);
}

#[test]
fn what_was_granted_between_two_passes_goes_with_the_lead() {
    use crate::ptp_unicast::Grantor;
    let mut grantor = Grantor::new(
        identity(1),
        0,
        PtpProfile::Aes67Media,
        UnicastClients::default(),
        1,
    );
    grantor.set_subnets(vec![(SERVER, MASK)]);
    grantor.poll(false, 0);
    let bytes = request(identity(9), &ALL);
    let message = signaling::parse(&bytes).unwrap();
    // It led for a moment.
    let from = Some(IpAddr::V4(near(9)));
    assert!(grantor.signaling(&message, from, true, 1_000_000).is_some());
    let (due, cancels) = grantor.poll(false, 2_000_000);
    assert_eq!((due.len(), cancels.len()), (0, 1));
    assert_eq!(grantor.status(3_000_000).clients, 0);
}

#[test]
fn leaving_withdraws_everything_once() {
    let mut net = leading(&[FAR], vec![(FAR, client(9, &[SERVER]), 0)]);
    net.run(10.0);
    let last = net.nodes[0].clock.leave(net.now);
    assert_eq!(last.len(), 1);
    net.send(0, last, net.now);
    net.nodes[0].up = false;
    net.run(0.1);
    let state = net.nodes[1].clock.unicast_status(net.now).unwrap().masters[0]
        .unwrap()
        .state;
    assert_eq!(state, UnicastState::Withdrew);
    assert!(net.nodes[0]
        .clock
        .poll(net.now)
        .iter()
        .all(|t| t.to.is_none()));
}

/// Both sides ours, for an hour a seed: loss, either side started again,
/// the leader changed, clients on both subnets.
#[test]
fn long_random_runs_of_both_sides() {
    let runs = std::env::var("ANYWAY_STREAM_UNICAST_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(4u64);
    for run in 1..=runs {
        random_run(run);
    }
}

fn random_run(run: u64) {
    let both = [SERVER, STANDBY];
    let clients = [FAR, Ipv4Addr::new(198, 51, 100, 10), near(30)];
    let mut nodes = vec![
        (SERVER, server(1, 100, &clients[..2]), 1_000),
        (STANDBY, server(2, 110, &clients[..2]), 1_000),
    ];
    nodes.extend(
        clients
            .iter()
            .enumerate()
            .map(|(n, &at)| (at, client(9 + n as u8, &both), 0)),
    );
    let mut net = Routed::new(nodes);
    net.seed = run.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut calm_since = 0;
    let mut identities = 40u8;
    for _ in 0..3_600 {
        match net.random(60) {
            // One server at most is down.
            0 if net.nodes[0].up && net.nodes[1].up => {
                let n = net.random(2) as usize;
                net.nodes[n].up = false;
                calm_since = net.now;
            }
            1 | 2 => {
                for n in 0..2 {
                    if !net.nodes[n].up {
                        // Started again: it knows of no client, and its own
                        // time is the other's, as the system clock would be.
                        let config = server(n as u8 + 1, 100 + 10 * n as u8, &clients[..2]);
                        let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 1_000 * S));
                        clock.set_subnets(vec![(net.nodes[n].at, MASK)]);
                        net.nodes[n].clock = clock;
                        net.nodes[n].up = true;
                        calm_since = net.now;
                    }
                }
            }
            3 => {
                net.lossy = [0, 0, 20, 5][net.random(4) as usize];
                calm_since = net.now;
            }
            4 => {
                let n = 2 + net.random(3) as usize;
                identities = identities.checked_add(1).unwrap_or(40);
                let mut clock =
                    OrdinaryClock::new(client(identities, &both), ClockModel::fixed(0, 0));
                clock.set_subnets(vec![(net.nodes[n].at, MASK)]);
                net.nodes[n].clock = clock;
                calm_since = net.now;
            }
            _ => {}
        }
        net.run(1.0);
        let leader =
            (0..2).find(|&n| net.nodes[n].up && net.nodes[n].clock.status().role == Role::Master);
        for n in 2..5 {
            let locked = net.nodes[n].clock.status().locked();
            if let (true, Some(leader)) = (locked, leader) {
                let off = net.off_by(n, leader);
                assert!(off.abs() < 1_000_000, "run {run}: {off} ns");
            }
            assert!(
                // A clock that heard a better one only just waits up to 64 s
                // for it before it leads (`ServeGuard`).
                locked || net.lossy > 0 || net.now - calm_since < 90 * S,
                "run {run} at {} s, calm since {} s, client {n}: {:?}",
                net.now / S,
                calm_since / S,
                net.nodes[n].clock.unicast_status(net.now)
            );
        }
    }
    assert_eq!(net.expired, 0);
}
