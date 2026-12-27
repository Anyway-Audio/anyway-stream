// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A `PtpService` that follows by address, on real sockets on loopback: at
//! 127.0.0.1, with a serving clock at 127.0.0.2 run by the test. The two
//! `PtpService`s of a machine cannot stand in for each other's ends (each
//! takes the ports for itself), so a server on real sockets, between
//! subnets, is `scripts/unicast-ptp-lab.sh`'s to try.
//!
//! Built with the `test-hooks` feature only, on ports of its own.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::net::{local_now_ns, LinkKind};
use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock, Port, Role, Transmit};
use anyway_stream::proto::ptp::{signaling, ClockIdentity, PortIdentity};
use anyway_stream::ptp_service::{PtpConfig, PtpService, Serve, TestNetwork};
use anyway_stream::ptp_unicast::{UnicastClients, UnicastState, UnicastTable};

const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;
const THERE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

fn network(event_port: u16) -> TestNetwork {
    TestNetwork {
        group: Ipv4Addr::new(239, 255, 77, 91),
        event_port,
        general_port: event_port + 1,
        link: Some(LinkKind::Wired),
    }
}

fn following() -> PtpConfig {
    let mut config = PtpConfig::follow(110);
    config.unicast.masters = UnicastTable::new(&[IpAddr::V4(THERE)]).unwrap();
    config
}

/// A clock at [`THERE`] that serves the address [`HERE`].
struct Server {
    clock: OrdinaryClock,
    sockets: [UdpSocket; 2],
    ports: [u16; 2],
    /// Signaling messages heard.
    heard: Vec<Vec<u8>>,
}

impl Server {
    fn new(ports: [u16; 2]) -> Self {
        let identity = PortIdentity {
            clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 7]),
            port: 1,
        };
        let mut config = ClockConfig::preferred(110, identity, 100, 128);
        config.unicast_serve = true;
        config.unicast_clients = UnicastClients::new(&[IpAddr::V4(HERE)]).unwrap();
        let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 5_000_000_000_000));
        // It leads by the time the follower asks.
        let now = local_now_ns();
        clock.poll(now - 20_000_000_000);
        clock.poll(now);
        assert_eq!(clock.status().role, Role::Master);
        let sockets = ports.map(|port| {
            let socket = UdpSocket::bind((THERE, port)).unwrap();
            socket.set_nonblocking(true).unwrap();
            socket
        });
        Server {
            clock,
            sockets,
            ports,
            heard: Vec::new(),
        }
    }

    fn send(&mut self, transmits: Vec<Transmit>) {
        for transmit in transmits {
            let Some(to) = transmit.to else {
                continue;
            };
            assert_eq!(to.ip(), IpAddr::V4(HERE));
            let n = usize::from(transmit.port == Port::General);
            let to = SocketAddrV4::new(HERE, self.ports[n]);
            let before = local_now_ns();
            self.sockets[n].send_to(&transmit.bytes, to).unwrap();
            if let Some(report) = transmit.report {
                let follow_up = self.clock.sent_between(report, before, local_now_ns());
                self.send(follow_up);
            }
        }
    }

    fn run_until(&mut self, most: Duration, mut done: impl FnMut(&Server) -> bool) -> bool {
        let end = Instant::now() + most;
        while Instant::now() < end {
            let mut buf = [0; 1500];
            for n in 0..2 {
                while let Ok((length, from)) = self.sockets[n].recv_from(&mut buf) {
                    let at = local_now_ns();
                    assert_eq!(from.ip(), IpAddr::V4(HERE));
                    let message = &buf[..length];
                    if signaling::parse(message).is_ok() {
                        self.heard.push(message.to_vec());
                    }
                    let replies = self.clock.handle_message_from(message, at, Some(HERE));
                    self.send(replies);
                }
            }
            let due = self.clock.poll(local_now_ns());
            self.send(due);
            if done(self) {
                return true;
            }
            // Not a wait for either socket: a Delay_Req on the other would be
            // stamped as late as that takes, 2 ms and more, and the follower
            // would be off by half of it.
            std::thread::sleep(Duration::from_micros(100));
        }
        false
    }
}

#[test]
fn a_clock_is_followed_by_address_on_real_sockets_and_told_when_this_one_goes() {
    let ports = [29_319, 29_320];
    let mut server = Server::new(ports);
    let service = PtpService::start_for_test(HERE, following(), network(ports[0])).unwrap();
    let locked = server.run_until(Duration::from_secs(20), |_| service.status().locked());
    let status = service.unicast_status().unwrap();
    assert!(locked, "{status:?}");
    assert!(matches!(
        status.masters[0].unwrap().state,
        UnicastState::Followed { .. }
    ));
    assert_eq!(service.status().role, Role::Follower);
    let given = service.clock().unwrap();
    let (at, truth) = (local_now_ns(), server.clock.clock().unwrap());
    let off = given.ptp_ns(at) - truth.ptp_ns(at);
    assert!(off.abs() < 1_000_000, "off by {off} ns");
    assert_eq!(service.unaddressed_for_test(), 0);
    assert_eq!(server.clock.unicast_serving(at).unwrap().clients, 1);

    // It goes: one message with three cancels, at once.
    let heard = server.heard.len();
    drop(service);
    assert!(server.run_until(Duration::from_secs(5), |s| s.heard.len() > heard));
    let last = signaling::parse(server.heard.last().unwrap()).unwrap();
    assert_eq!(last.tlvs().count(), 3);
    let now = local_now_ns();
    assert_eq!(server.clock.unicast_serving(now).unwrap().clients, 0);
}

/// Beside another program on the ports it would take what is sent to that
/// one: it does not start, and says why.
#[test]
fn it_does_not_start_while_another_program_holds_a_ptp_port() {
    for (n, port) in [(0u16, 29_419), (1, 29_429)] {
        let other = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port + n)).unwrap();
        let mut serving = PtpConfig::prefer(110, 100);
        serving.unicast.serve = true;
        for config in [following(), serving] {
            let error = PtpService::start_for_test(HERE, config, network(port))
                .err()
                .expect("it started");
            assert_eq!(error.kind(), ErrorKind::AddrInUse, "{error}");
            let said = error.to_string();
            assert!(said.contains("another program"), "{said}");
            assert!(said.contains(&(port + n).to_string()), "{said}");
        }
        drop(other);
        let service = PtpService::start_for_test(HERE, following(), network(port)).unwrap();
        drop(service);
    }
}

#[test]
fn what_cannot_work_is_refused_as_it_starts() {
    let refused = |config: PtpConfig| {
        let error = PtpService::start_for_test(HERE, config, network(29_519))
            .err()
            .expect("it started");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        error.to_string()
    };
    let table = |ip: Ipv4Addr| UnicastTable::new(&[IpAddr::V4(ip)]).unwrap();

    let mut config = following();
    config.serve = Serve::ByQuality;
    assert!(refused(config).contains("gives no time to others"));
    let mut config = following();
    config.unicast.masters = table(HERE);
    assert!(refused(config).contains("own address"));
    config.unicast.masters = table(Ipv4Addr::new(192, 0, 2, 1));
    assert!(refused(config).contains("cannot be reached"));
    let mut config = following();
    config.unicast.duration_s = 5;
    assert!(refused(config).contains("10 to 1000"));
    let mut config = following();
    config.delay_mechanism = Some(anyway_stream::ptp_service::DelayMechanism::P2P);
    assert!(refused(config).contains("delay request-response"));
    let mut config = following();
    config.unicast.serve = true;
    assert!(refused(config).contains("give clock addresses, or serve"));
    let mut config = PtpConfig::follow(110);
    config.unicast.serve = true;
    assert!(refused(config).contains("only follows"));
    let mut config = PtpConfig::prefer(110, 100);
    config.unicast.clients = UnicastClients::new(&[IpAddr::V4(THERE)]).unwrap();
    assert!(refused(config).contains("not asked for"));
}
