// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! No panic is reachable from packets, limits or times: random limits
//! (zeros and ones among them) times mutated real packets times random
//! times, a few hundred thousand cases.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use paradiso_dns::responder::{
    IfIndex, Responder, ResponderLimits, ServiceSpec, ServiceType, HOST_TTL,
};
use paradiso_dns::{
    Edns, Message, Name, Question, Record, RecordData, Txt, TYPE_ANY, TYPE_PTR, TYPE_SRV,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

fn limits(rng: &mut Rng) -> ResponderLimits {
    let small = |rng: &mut Rng| rng.pick(&[0usize, 1, 2, 3, 8, 64]);
    let mut limits = ResponderLimits::default();
    limits.max_services = small(rng);
    limits.max_interfaces = small(rng);
    limits.max_addresses = small(rng);
    limits.max_pending = small(rng);
    limits.max_transmits = small(rng);
    limits.max_events = small(rng);
    limits.max_destinations = small(rng);
    limits.max_txt_len = rng.pick(&[0, 1, 100, 300, 1300]);
    limits.max_message_len = rng.pick(&[0, 1, 511, 512, 513, 1472, 9000, 65535]);
    limits.unicast_rate = rng.pick(&[0, 1, 20, u32::MAX]);
    limits.unicast_burst = rng.pick(&[0, 1, 20, u32::MAX]);
    limits.unicast_per_destination = rng.pick(&[0, 1, 2, u32::MAX]);
    limits
}

/// Real packets: what responders send, and the queries they answer.
fn corpus() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for seed in 0..3 {
        let mut r = Responder::new(name("amp-1.local"), seed, ResponderLimits::default()).unwrap();
        r.interface_up(IfIndex(1), &[Ipv4Addr::new(192, 0, 2, 10)], 0);
        let mut spec = ServiceSpec::new(
            "Mix",
            ServiceType::new("_oca._tcp", "local")
                .unwrap()
                .with_subtype("_amp")
                .unwrap(),
            65000,
        );
        spec.txt = Txt::new(["txtvers=1", "protovers=1"]).unwrap();
        let id = r.register(spec, 0).unwrap();
        let mut now = 0;
        for _ in 0..40 {
            let Some(next) = r.next_deadline() else {
                break;
            };
            now = next;
            while let Some(t) = r.poll_transmit(now) {
                out.push(t.bytes);
            }
        }
        r.withdraw(id, now);
        while let Some(t) = r.poll_transmit(now) {
            out.push(t.bytes);
        }
    }
    let instance = name("Mix._oca._tcp.local");
    let mut qu = Question::new(name("_oca._tcp.local"), TYPE_PTR);
    qu.unicast_response = true;
    let mut known = Message::query(vec![qu, Question::new(instance.clone(), TYPE_SRV)]);
    known.answers = vec![Record::new(
        name("_oca._tcp.local"),
        4500,
        RecordData::Ptr(instance.clone()),
    )];
    known.truncated = true;
    known.edns = Some(Edns::new(9000));
    out.push(known.write().unwrap());
    let mut probe = Message::query(vec![
        Question::new(name("amp-1.local"), TYPE_ANY),
        Question::new(instance.clone(), TYPE_ANY),
    ]);
    probe.authorities = vec![
        Record::new(
            name("amp-1.local"),
            HOST_TTL,
            RecordData::A(Ipv4Addr::new(192, 0, 2, 99)),
        ),
        Record::new(
            instance,
            HOST_TTL,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 1,
                target: name("amp-9.local"),
            },
        ),
    ];
    out.push(probe.write().unwrap());
    out
}

#[test]
fn no_panic_from_limits_packets_or_times() {
    let corpus = corpus();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut cases = 0u64;
    let mut packets = 0u64;
    let mut readable = 0u64;
    let mut refused = 0u64;
    let mut accepted = 0;
    let mut config = 0;
    while accepted < 300 {
        config += 1;
        let limits = limits(&mut rng);
        let host = if config % 7 == 0 {
            "h.local"
        } else {
            "amp-1.local"
        };
        let Ok(mut r) = Responder::new(name(host), rng.next(), limits) else {
            refused += 1;
            continue;
        };
        accepted += 1;
        let mut now = rng.pick(&[0u64, 1, u64::MAX / 2, u64::MAX - 10_000, u64::MAX - 1]);
        for index in 1..=rng.below(3) as u32 + 1 {
            r.interface_up(
                IfIndex(index),
                &[Ipv4Addr::new(192, 0, 2, index as u8)],
                now,
            );
        }
        let mut ids = Vec::new();
        for n in 0..rng.below(4) {
            let spec = ServiceSpec::new(
                format!("Mix {n}"),
                ServiceType::new("_oca._tcp", "local").unwrap(),
                1,
            );
            if let Ok(id) = r.register(spec, now) {
                ids.push(id);
            }
        }
        for case in 0..1000 {
            cases += 1;
            // Half the time the query or the probe (the last two).
            let pick = if rng.below(2) == 0 {
                corpus.len() - 1 - rng.below(2) as usize
            } else {
                rng.below(corpus.len() as u64) as usize
            };
            let mut bytes = corpus[pick].clone();
            for _ in 0..rng.below(4) {
                if bytes.is_empty() {
                    break;
                }
                let at = rng.below(bytes.len() as u64) as usize;
                bytes[at] = rng.next() as u8;
            }
            if rng.below(20) == 0 {
                bytes.truncate(rng.below(bytes.len() as u64 + 1) as usize);
            }
            // Times: mostly forwards, sometimes back, sometimes the end.
            now = match rng.below(50) {
                0 => now.saturating_sub(rng.below(10_000)),
                1 => u64::MAX - rng.below(3),
                _ => now.saturating_add(rng.below(300)),
            };
            let port = rng.pick(&[5353u16, 5353, 40000, 0]);
            let from = SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(192, 0, 2, rng.below(4) as u8 + 50),
                port,
            ));
            let interface = IfIndex(rng.below(4) as u32);
            readable += u64::from(Message::parse(&bytes).is_ok());
            r.handle(interface, from, &bytes, now);
            match rng.below(200) {
                0 => {
                    if let Some(&id) = ids.first() {
                        let _ = r.update(id, None, Some(rng.next() as u16), now);
                    }
                }
                1 => {
                    if let Some(id) = ids.pop() {
                        r.withdraw(id, now);
                    }
                }
                2 => r.interface_down(IfIndex(rng.below(4) as u32)),
                3 => {
                    r.interface_up(
                        IfIndex(rng.below(4) as u32),
                        &[Ipv4Addr::new(192, 0, 2, 9)],
                        now,
                    );
                }
                // Late, so that most cases meet a working responder.
                4 if case > 950 => r.shutdown(now),
                _ => {}
            }
            let deadline = r.next_deadline();
            if rng.below(3) == 0 {
                if let Some(deadline) = deadline {
                    now = now.max(deadline);
                }
            }
            // A drain ends: no call keeps making packets at one time.
            let mut drained = 0;
            while r.poll_transmit(now).is_some() {
                drained += 1;
                packets += 1;
                assert!(drained < 10_000, "config {config}: drain does not end");
            }
            while r.poll_event().is_some() {}
        }
    }
    assert!(cases >= 200_000, "{cases} cases");
    eprintln!("{cases} cases ({readable} readable), {packets} packets out; {refused} of {config} limit sets refused");
    assert!(
        packets > 10_000,
        "the cases did little: {packets} packets out"
    );
}
