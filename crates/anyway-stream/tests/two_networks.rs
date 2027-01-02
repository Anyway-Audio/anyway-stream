// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A computer in two networks (two cards, two VLANs, two bridges) hears
//! only the one it was asked to listen in, also when both use the same
//! multicast group and another socket or program of this computer listens
//! to it in the other network. And what it should hear goes on: a stream
//! sent to its address, one from this computer itself, and one whose
//! interface address moves to another interface.
//!
//! Linux only, ignored by default, and each test does nothing unless
//! `ANYWAY_STREAM_TWO_NETWORKS=PID_A,PID_B,INTERFACE_A` names a process in
//! each sender's network namespace and the interface of the first network.
//! `scripts/two-networks.sh` makes the namespaces and runs this in each
//! arrangement. Never on a real network: documentation addresses only
//! (RFC 5737), and the script's own namespaces.

#![cfg(target_os = "linux")]

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyway_dns::browser::BrowseEvent;
use anyway_dns::driver::{InterfaceChoice, Mdns, MdnsConfig};
use anyway_dns::responder::ServiceSpec;
use anyway_dns::sd::ServiceType;
use anyway_stream::browse::{Browser, Lookup, StreamEvent};
use anyway_stream::foot::Foot;
use anyway_stream::net;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sap;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::ptp_look::{LeaderSeen, PtpLook, Winner};
use anyway_stream::ptp_service::{PtpConfig, PtpOptions, PtpService};
use anyway_stream::ravenna;
use anyway_stream::receive_session::{
    Leg, LegState, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiveTarget, ReceiverClass,
    RedundancyOptions, StreamDescription,
};
use anyway_stream::redescribe::DescriptionSource;
use anyway_stream::sender::Packetizer;
use socket2::{Domain, Socket, Type};

/// This computer's addresses, and the senders'.
const HERE_A: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 2);
const HERE_B: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 2);
const SENDER_A: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
const SECOND_IN_A: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 3);
const SENDER_B: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 1);

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 250, 90);
const PORT: u16 = 5004;
const FRAMES: u32 = 48;
/// What the right device sends, and the wrong one.
const RIGHT: f32 = 0.25;
const WRONG: f32 = -0.25;

struct Networks {
    a: u32,
    b: u32,
    interface_a: String,
    _one_at_a_time: MutexGuard<'static, ()>,
}

fn networks() -> Option<Networks> {
    static TURN: Mutex<()> = Mutex::new(());
    let Ok(value) = env_alias::var("ANYWAY_STREAM_TWO_NETWORKS") else {
        eprintln!("skipped: run scripts/two-networks.sh");
        return None;
    };
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut parts = value.split(',');
    let mut next = || parts.next().expect("PID_A,PID_B,INTERFACE_A");
    Some(Networks {
        a: next().parse().unwrap(),
        b: next().parse().unwrap(),
        interface_a: next().to_string(),
        _one_at_a_time: turn,
    })
}

/// Also after a test that failed halfway: what the tests change in the
/// networks is as it was, so the next one begins as if it were the first.
impl Drop for Networks {
    fn drop(&mut self) {
        let card = &self.interface_a;
        put_back(&format!(
            "link del lead\nlink del look\nlink del beside\nlink del one\nlink del two\n\
             link del three\nlink del br-new\nroute del 224.0.0.0/4 dev {card}\n\
             addr replace {HERE_A}/24 dev {card}\n"
        ));
        let _ = std::fs::write("/proc/sys/net/ipv4/conf/all/arp_ignore", "0");
        inside(self.a, || {
            put_back(&format!("neigh del {HERE_A} dev far\n"))
        });
        inside(self.b, || {
            put_back(&format!("route del {HERE_A}/32 dev far\n"))
        });
    }
}

/// Runs `ip` with each of `lines`, whether or not there is anything to undo.
/// Never panics: it runs while a failed test unwinds.
fn put_back(lines: &str) {
    use std::io::Write;
    use std::process::Stdio;
    let ip = Command::new("ip")
        .args(["-force", "-batch", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut ip) = ip else { return };
    if let Some(mut input) = ip.stdin.take() {
        let _ = input.write_all(lines.as_bytes());
    }
    let _ = ip.wait();
}

/// Runs `make` in the network namespace of process `pid`: the sockets and
/// threads it makes stay there.
fn inside<T: Send>(pid: u32, make: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let there = std::fs::File::open(format!("/proc/{pid}/ns/net")).unwrap();
                // SAFETY: an open namespace file; only this thread moves.
                let done = unsafe { libc::setns(there.as_raw_fd(), libc::CLONE_NEWNET) };
                assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
                make()
            })
            .join()
            .unwrap()
    })
}

/// A device: a socket in the namespace of `pid` that sends from `from`,
/// and the RTP packets it sends.
struct Device {
    socket: UdpSocket,
    packetizer: Packetizer,
    level: f32,
    next: u32,
}

impl Device {
    fn at(pid: u32, from: Ipv4Addr, ssrc: u32, level: f32) -> Device {
        let socket = inside(pid, || {
            let socket = net::open_sender(from, 8, 0).unwrap();
            // The interface, by its own index: B holds two addresses.
            let far = net::interfaces()
                .into_iter()
                .find(|(name, _)| name == "far")
                .unwrap()
                .1;
            socket2::SockRef::from(&socket)
                .set_multicast_if_v4(&far)
                .unwrap();
            socket
        });
        Device::new(socket, ssrc, level)
    }

    fn new(socket: UdpSocket, ssrc: u32, level: f32) -> Device {
        Device {
            socket,
            packetizer: Packetizer::new(97, Encoding::L24, 2, ssrc, 1000),
            level,
            next: 0,
        }
    }

    fn send(&mut self, to: Ipv4Addr) {
        let samples = vec![self.level; FRAMES as usize * 2];
        let mut out = Vec::new();
        self.packetizer
            .packet(self.next * FRAMES, &samples, &mut out);
        self.next += 1;
        // Nobody there is no failure here.
        let _ = self.socket.send_to(&out, SocketAddrV4::new(to, PORT));
    }
}

/// The devices send to `to`, a packet a millisecond each, `count` times.
fn play(devices: &mut [&mut Device], to: Ipv4Addr, count: u32) {
    let start = Instant::now();
    for i in 0..count {
        for device in devices.iter_mut() {
            device.send(to);
        }
        let due = start + Duration::from_millis(u64::from(i) + 1);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    std::thread::sleep(Duration::from_millis(100));
}

fn stream(destination: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: "programme".to_string(),
        origin: SENDER_A,
        session_id: 1,
        session_version: 1,
        destination,
        port: PORT,
        ttl: 8,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: FRAMES,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(0),
        source: None,
    }
}

fn session(interface: Ipv4Addr, destination: Ipv4Addr) -> ReceiveSession {
    ReceiveSession::start(
        interface,
        &stream(destination),
        None,
        ReceiveOptions::default(),
    )
    .expect("a session")
}

/// Another program that listens to `group` in the second network.
fn another_program(group: Ipv4Addr, port: u16) -> UdpSocket {
    net::open_receiver(group, port, HERE_B, true).expect("joins")
}

/// How many of the first `packets` packets are held as audio of the right
/// device, and of the wrong one.
fn audio(session: &ReceiveSession, packets: u32) -> (u32, u32) {
    let mut reader = session.reader();
    let mut out = vec![0.0f32; FRAMES as usize * 2];
    let (mut right, mut wrong) = (0, 0);
    for i in 0..packets {
        reader.read(i * FRAMES, &mut out);
        right += u32::from(out[0] > 0.1);
        wrong += u32::from(out[0] < -0.1);
    }
    (right, wrong)
}

#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_stream_is_not_taken_from_the_other_network() {
    let Some(n) = networks() else { return };
    let heard = session(HERE_A, GROUP);
    let _other = another_program(GROUP, PORT);
    let mut wrong = Device::at(n.b, SENDER_B, 0xB, WRONG);
    let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    // The other network's device is there first, then both.
    play(&mut [&mut wrong], GROUP, 200);
    let counts = heard.counts();
    println!("measured: the other network alone: {counts:?}");
    println!(
        "measured: audio held (right, wrong): {:?}",
        audio(&heard, 200)
    );
    assert_eq!(counts.packets, 0, "the other network's device is played");
    play(&mut [&mut right, &mut wrong], GROUP, 200);
    let (right, wrong) = audio(&heard, 200);
    assert!(right > 190, "{right} right, {wrong} wrong");
    assert_eq!(wrong, 0);
    assert_eq!(heard.counts().other_senders, 0);
}

/// A description that names its sender: the check on arrival leaves out
/// the other network's device, but not one that has the same address
/// there.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn nor_when_the_sender_is_named_and_has_its_address_in_both() {
    let Some(n) = networks() else { return };
    let mut taken = Vec::new();
    for (from, what) in [
        (SENDER_B, "another address"),
        (SENDER_A, "the same address"),
    ] {
        for joined_for in [false, true] {
            let options = ReceiveOptions::default();
            let info = stream(GROUP);
            let heard = match joined_for {
                false => ReceiveSession::start_from(HERE_A, &info, None, options, SENDER_A),
                true => {
                    let fixed = DescriptionSource::Fixed;
                    ReceiveSession::start_filtered(HERE_A, &info, None, options, fixed, &[SENDER_A])
                }
            }
            .expect("a session");
            let _other = another_program(GROUP, PORT);
            let mut wrong = Device::at(n.b, from, 0xB, WRONG);
            play(&mut [&mut wrong], GROUP, 100);
            println!(
                "measured: {what}, joined for the sender {joined_for}: {} taken, {} left out",
                heard.counts().packets,
                heard.foreign_packets()
            );
            taken.push(heard.counts().packets);
            let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
            play(&mut [&mut right], GROUP, 100);
            let (right, _) = audio(&heard, 100);
            assert!(right > 90, "{right} right");
        }
    }
    assert_eq!(taken, [0; 4]);
}

fn on_two_paths(legs: [Leg; 2]) -> ReceiveSession {
    ReceiveSession::start_redundant(
        &legs,
        ReceiveClock::Ptp(None),
        ReceiveOptions::default(),
        RedundancyOptions::new(ReceiverClass::A),
        StreamDescription::of(&legs[0].stream),
    )
    .expect("a session on two legs")
}

/// ST 2022-7, one group in both networks, told apart by the senders named:
/// one path cut, the other's packets must not pass for its, or the stream
/// is called protected and is not.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_path_that_is_cut_is_not_kept_up_by_the_other() {
    let Some(n) = networks() else { return };
    let heard = on_two_paths([
        Leg::new(HERE_A, &stream(GROUP)).only_from(SENDER_A),
        Leg::new(HERE_B, &stream(GROUP)).only_from(SENDER_B),
    ]);
    let mut a = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    let mut b = Device::at(n.b, SENDER_B, 0xA, RIGHT);
    let taken = |leg| heard.leg_counts(leg).unwrap();
    play(&mut [&mut a, &mut b], GROUP, 300);
    assert!(heard.protected());
    let before = [taken(0), taken(1)];
    play(&mut [&mut a], GROUP, 300);
    println!(
        "measured: {before:?}, then the second cut: {:?}, {:?}, left out {} and {}",
        taken(1),
        heard.leg_state(1),
        heard.leg_foreign_packets(0),
        heard.leg_foreign_packets(1)
    );
    assert_eq!(taken(1).packets, before[1].packets);
    assert_ne!(heard.leg_state(1), Some(LegState::Active));
    assert!(!heard.protected(), "called protected on one path");
    assert_eq!([before[0].duplicates, before[1].duplicates], [0, 0]);
    assert!(taken(0).packets > 590 && before[1].packets > 290);
    assert_eq!(heard.leg_foreign_packets(0), 0);
    assert_eq!(heard.leg_foreign_packets(1), 0);
}

/// ST 2022-7, a group for each path, no sender named: a device that sends
/// to the first path's group in the second network is not the stream.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_path_does_not_take_its_group_from_the_other_network() {
    let Some(n) = networks() else { return };
    let second = Ipv4Addr::new(239, 69, 250, 91);
    let heard = on_two_paths([
        Leg::new(HERE_A, &stream(GROUP)),
        Leg::new(HERE_B, &stream(second)),
    ]);
    let _other = another_program(GROUP, PORT);
    let mut wrong = Device::at(n.b, SENDER_B, 0xB, WRONG);
    play(&mut [&mut wrong], GROUP, 100);
    let first = heard.leg_counts(0).unwrap().packets;
    println!(
        "measured: alone: {first} taken, audio (right, wrong) {:?}",
        audio(&heard, 100)
    );
    let mut a = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    let mut b = Device::at(n.b, SENDER_B, 0xA, RIGHT);
    let start = Instant::now();
    for i in 0..300u64 {
        a.send(GROUP);
        b.send(second);
        wrong.send(GROUP);
        let due = start + Duration::from_millis(i + 1);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    std::thread::sleep(Duration::from_millis(100));
    let (right, played_wrong) = audio(&heard, 400);
    println!("measured: with the stream: {right} right, {played_wrong} wrong of 300");
    assert_eq!(first, 0);
    assert!(right > 290 && played_wrong == 0);
}

/// SAP: what is announced in the other network is not listed.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn announcements_are_told_by_the_network_they_come_in_on() {
    let Some(n) = networks() else { return };
    let mut here = Browser::start(HERE_A, &Lookup::Multicast).expect("a browser");
    let mut there = Browser::start(HERE_B, &Lookup::Multicast).expect("a browser");
    let announce = |pid, from, name: &str, id| {
        let device = Device::at(pid, from, 1, RIGHT);
        let mut described = stream(GROUP);
        described.name = name.to_string();
        described.origin = from;
        described.session_id = u64::from(id);
        let packet = sap::write(false, id, from, &described.to_sdp());
        for _ in 0..3 {
            device
                .socket
                .send_to(&packet, (sap::MULTICAST, sap::PORT))
                .unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    announce(n.a, SENDER_A, "in A", 1);
    announce(n.b, SENDER_B, "in B", 2);
    let listed = |browser: &mut Browser| {
        let mut events = Vec::new();
        for _ in 0..12 {
            browser.poll(&mut events).unwrap();
        }
        let mut names: Vec<String> = events
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::Found { stream, .. } => Some(stream.name),
                _ => None,
            })
            .collect();
        names.sort();
        names
    };
    let (in_a, in_b) = (listed(&mut here), listed(&mut there));
    println!("measured: listed in A {in_a:?}, in B {in_b:?}");
    assert_eq!(in_a, ["in A"]);
    assert_eq!(in_b, ["in B"]);
}

/// Multicast DNS, as `RavennaBrowser` starts it: a driver for each
/// interface never lists what is in the other network. Whether each finds
/// what is in its own is only said: with `anyway-dns` 0.1.0-beta.15, two
/// drivers of one program on two interfaces may each be handed the other's
/// packets (`SO_REUSEPORT`, see `net::open_receiver`), and drop them.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn names_are_never_told_of_the_other_network() {
    let Some(n) = networks() else { return };
    let service = || ServiceType::new("_rtsp._tcp", "local").unwrap();
    let start = |address: Ipv4Addr| {
        let mut config = MdnsConfig::default();
        config.interfaces = InterfaceChoice::Addresses(vec![address]);
        Mdns::start(config).expect("a driver")
    };
    let browsers = [start(HERE_A), start(HERE_B)];
    let browses = browsers
        .each_ref()
        .map(|mdns| mdns.browse(vec![service()]).unwrap());
    let devices = [
        inside(n.a, || start(SENDER_A)),
        inside(n.b, || start(SENDER_B)),
    ];
    let _registered = [("in A", &devices[0]), ("in B", &devices[1])].map(|(name, mdns)| {
        mdns.register(ServiceSpec::new(name, service(), 554))
            .unwrap()
    });
    let mut found = [Vec::new(), Vec::new()];
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        for (browse, found) in browses.iter().zip(&mut found) {
            if let Some(BrowseEvent::Found(info)) = browse.recv_timeout(Duration::from_millis(20)) {
                found.push(info.instance);
            }
        }
    }
    let astray = browsers
        .each_ref()
        .map(|mdns| mdns.stats().unwrap().wrong_interface);
    println!("measured: found {found:?}, handed the other network's packets {astray:?}");
    assert!(!found[0].contains(&"in B".to_string()));
    assert!(!found[1].contains(&"in A".to_string()));
}

/// Sockets on one group and port in both networks, two in the first (two
/// programs), one in the second: each is given its own network's packets,
/// all of them, whatever ports the senders have. Bound to the group, as an
/// audio session's, or to the port, as a PTP service's.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn every_socket_gets_its_own_networks_packets_and_no_others() {
    let Some(n) = networks() else { return };
    let mut wrong = Vec::new();
    for bind_group in [true, false] {
        for port in 6000..6020 {
            let open = |here| {
                let socket = net::open_receiver(GROUP, port, here, bind_group).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_millis(20)))
                    .unwrap();
                socket
            };
            let sockets = [open(HERE_A), open(HERE_A), open(HERE_B)];
            let [a, b] =
                [(n.a, SENDER_A), (n.b, SENDER_B)].map(|(pid, from)| Device::at(pid, from, 1, 0.0));
            for _ in 0..5 {
                a.socket.send_to(b"A", (GROUP, port)).unwrap();
                b.socket.send_to(b"B", (GROUP, port)).unwrap();
            }
            let heard = sockets.each_ref().map(all_heard);
            if heard != ["AAAAA", "AAAAA", "BBBBB"] {
                wrong.push((bind_group, port, heard));
            }
        }
    }
    println!("measured: {} of 40 wrong: {:?}", wrong.len(), wrong.first());
    assert!(wrong.is_empty());
}

/// Two streams on one group and port in one network, told apart by their
/// senders, each joined for its own (IGMPv3): each is heard.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn two_streams_of_one_group_are_told_apart_by_their_senders() {
    let Some(n) = networks() else { return };
    let mut heard = Vec::new();
    for _ in 0..8 {
        let from = |sender| {
            let (info, options) = (stream(GROUP), ReceiveOptions::default());
            let fixed = DescriptionSource::Fixed;
            ReceiveSession::start_filtered(HERE_A, &info, None, options, fixed, &[sender]).unwrap()
        };
        let (one, two) = (from(SENDER_A), from(SECOND_IN_A));
        let mut first = Device::at(n.a, SENDER_A, 0xA, RIGHT);
        let mut second = Device::at(n.a, SECOND_IN_A, 0xB, WRONG);
        play(&mut [&mut first, &mut second], GROUP, 50);
        heard.push((one.counts().packets, two.counts().packets));
    }
    println!("measured: taken, of 50 each: {heard:?}");
    assert!(heard.iter().all(|&(a, b)| a > 45 && b > 45));
}

/// What must go on: a stream sent to this computer's own address, whatever
/// interface it comes in on, and one this computer sends itself.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_unicast_stream_and_this_computers_own_are_heard() {
    let Some(n) = networks() else { return };
    let heard = session(HERE_A, HERE_A);
    let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    play(&mut [&mut right], HERE_A, 100);
    assert!(heard.counts().packets > 90, "{:?}", heard.counts());
    drop(heard);

    // To the first network's address, in by the second.
    let ip = |pid: Option<u32>, words: &str| {
        let mut command = match pid {
            Some(pid) => {
                let mut command = Command::new("nsenter");
                command.args(["-t", &pid.to_string(), "-n", "ip"]);
                command
            }
            None => Command::new("ip"),
        };
        let done = command.args(words.split(' ')).status().unwrap();
        assert!(done.success(), "ip {words}");
    };
    ip(
        Some(n.b),
        "route add 198.51.100.2/32 dev far src 203.0.113.1",
    );
    let heard = session(HERE_A, HERE_A);
    let mut right = Device::at(n.b, SENDER_B, 0xA, RIGHT);
    play(&mut [&mut right], HERE_A, 100);
    ip(Some(n.b), "route del 198.51.100.2/32 dev far");
    assert!(heard.counts().packets > 90, "{:?}", heard.counts());
    drop(heard);

    for own in [HERE_A, Ipv4Addr::LOCALHOST] {
        let heard = session(own, GROUP);
        let sender = net::open_sender(own, 8, 0).unwrap();
        let mut right = Device::new(sender, 0xA, RIGHT);
        play(&mut [&mut right], GROUP, 100);
        assert!(heard.counts().packets > 90, "{own}: {:?}", heard.counts());
    }
}

/// A session on a stream sent to [`HERE_A`], taken only by the interface
/// that holds that address.
fn held_session() -> ReceiveSession {
    ReceiveSession::start_with(
        ReceiveTarget::one(HERE_A, &stream(HERE_A)).by_its_interface_only(),
        ReceiveClock::Ptp(None),
        ReceiveOptions::default(),
        StreamDescription::of(&stream(HERE_A)),
    )
    .expect("a session")
}

/// A session held to its interface, on a stream sent to that one's own
/// address: a device of the second network reaches that address too,
/// through the second interface, and is left out; the first network's and
/// this computer's own are heard. Not held, it hears all, as ever.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_unicast_stream_held_to_its_interface_is_taken_from_there_only() {
    let Some(n) = networks() else { return };
    let far = |words: &str| {
        let done = Command::new("nsenter")
            .args(["-t", &n.b.to_string(), "-n", "ip"])
            .args(words.split(' '))
            .status()
            .unwrap();
        assert!(done.success(), "ip {words}");
    };
    let start = |held: bool, to: Ipv4Addr| {
        let mut target = ReceiveTarget::one(HERE_A, &stream(to));
        if held {
            target = target.by_its_interface_only();
        }
        let description = StreamDescription::of(&stream(to));
        ReceiveSession::start_with(
            target,
            ReceiveClock::Ptp(None),
            ReceiveOptions::default(),
            description,
        )
    };
    far("route add 198.51.100.2/32 dev far src 203.0.113.1");
    let mut taken = Vec::new();
    for held in [false, true] {
        let heard = start(held, HERE_A).unwrap();
        // As the first network's device, by its address too.
        for from in [SENDER_B, SENDER_A] {
            let mut wrong = Device::at(n.b, from, 0xB, WRONG);
            play(&mut [&mut wrong], HERE_A, 100);
        }
        taken.push((heard.counts().packets, heard.foreign_packets()));
    }
    far("route del 198.51.100.2/32 dev far");
    println!(
        "measured: taken and left out, not held {:?}, held {:?}",
        taken[0], taken[1]
    );
    assert!(taken[0].0 > 190 && taken[1].0 == 0 && taken[1].1 > 190);

    let heard = start(true, HERE_A).unwrap();
    let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    play(&mut [&mut right], HERE_A, 1200);
    assert!(heard.counts().packets > 1190, "{:?}", heard.counts());
    drop(heard);
    let heard = start(true, HERE_A).unwrap();
    let mut own = Device::new(net::open_sender(HERE_A, 8, 0).unwrap(), 0xA, RIGHT);
    play(&mut [&mut own], HERE_A, 1200);
    assert!(heard.counts().packets > 1190, "{:?}", heard.counts());
    drop(heard);
    let refused = start(true, HERE_B)
        .err()
        .expect("not that interface's address");
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput);
}

/// The same stream in all that names one, in both networks at once: name,
/// session, origin, sender's address, group and port. Each session and each
/// browser has its own network's, to the last packet.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn two_streams_alike_in_all_but_their_network_are_never_mixed_up() {
    let Some(n) = networks() else { return };
    let heard = [session(HERE_A, GROUP), session(HERE_B, GROUP)];
    let mut browsers =
        [HERE_A, HERE_B].map(|here| Browser::start(here, &Lookup::Multicast).unwrap());
    let mut a = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    let mut b = Device::at(n.b, SENDER_A, 0xA, WRONG);
    for (device, payload_type) in [(&a, 97), (&b, 98)] {
        // The one thing that tells the two descriptions apart here.
        let mut described = stream(GROUP);
        described.payload_type = payload_type;
        let packet = sap::write(false, 7, SENDER_A, &described.to_sdp());
        for _ in 0..3 {
            device
                .socket
                .send_to(&packet, (sap::MULTICAST, sap::PORT))
                .unwrap();
        }
    }
    let listed = browsers.each_mut().map(|browser| {
        let mut events = Vec::new();
        for _ in 0..12 {
            browser.poll(&mut events).unwrap();
        }
        let types = events.iter().filter_map(|event| match event {
            StreamEvent::Found { stream, .. } => Some(stream.payload_type),
            _ => None,
        });
        types.collect::<Vec<_>>()
    });
    assert_eq!(listed, [vec![97], vec![98]]);
    play(&mut [&mut a, &mut b], GROUP, 400);
    let audio = heard.each_ref().map(|session| audio(session, 400));
    println!(
        "measured: audio (right, wrong) in A {:?}, in B {:?}",
        audio[0], audio[1]
    );
    assert!(audio[0].0 > 390 && audio[0].1 == 0);
    assert!(audio[1].0 == 0 && audio[1].1 > 390);
    for session in &heard {
        let counts = session.counts();
        assert_eq!((counts.other_senders, counts.duplicates), (0, 0));
    }
}

/// With no interface named (0.0.0.0) there is no other network: heard as
/// ever wherever this computer listens.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn with_no_interface_named_every_network_is_heard() {
    let Some(n) = networks() else { return };
    let ip = |words: &str| {
        let done = Command::new("ip").args(words.split(' ')).status().unwrap();
        assert!(done.success(), "ip {words}");
    };
    ip(&format!("route add 224.0.0.0/4 dev {}", n.interface_a));
    let heard = session(Ipv4Addr::UNSPECIFIED, GROUP);
    ip(&format!("route del 224.0.0.0/4 dev {}", n.interface_a));
    let _other = another_program(GROUP, PORT);
    let mut right = Device::at(n.b, SENDER_B, 0xA, RIGHT);
    play(&mut [&mut right], GROUP, 100);
    assert!(heard.counts().packets > 90, "{:?}", heard.counts());
}

/// Two programs, or two parts of one, each on the PTP of its own network:
/// each hears its clock, whichever ports the system gives them.
#[test]
#[ignore = "in network namespaces: scripts/two-networks.sh"]
fn a_clock_in_each_network_is_heard_by_the_one_that_listens_there() {
    let Some(networks) = networks() else {
        return;
    };
    let leader = |pid, address| {
        inside(pid, move || {
            let mut options = PtpOptions::follow(110);
            options.grandmaster = true;
            options.priority1 = 100;
            PtpService::start(address, options).unwrap()
        })
    };
    let leaders = [leader(networks.a, SENDER_A), leader(networks.b, SENDER_B)];
    let serving = Instant::now() + Duration::from_secs(20);
    while !leaders.iter().all(|leader| leader.status().serving()) {
        assert!(Instant::now() < serving, "no leader");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Which socket was given whose packets went by chance: 12 of these 16
    // clocks were deaf before the ports were shared as they are.
    let mut deaf = Vec::new();
    for start in 1..=8 {
        let here = [HERE_A, HERE_B]
            .map(|address| PtpService::start_with(address, PtpConfig::follow(110)).unwrap());
        let until = Instant::now() + Duration::from_secs(10);
        while !here.iter().all(|clock| clock.status().locked()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        for (clock, leader) in here.iter().zip(&leaders) {
            if clock.status().grandmaster() != Some(leader.status().identity) {
                deaf.push((start, clock.receive_counts()));
            }
            assert!(!clock.status().serving());
        }
    }
    assert!(deaf.is_empty(), "{} of 16 deaf: {deaf:?}", deaf.len());
}

/// A program of the same user that shares `GROUP`'s port by `SO_REUSEPORT`
/// alone, listening in the second network.
fn a_program_with_reuse_port_alone(port: u16) -> UdpSocket {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
    socket.set_reuse_port(true).unwrap();
    socket.bind(&SocketAddrV4::new(GROUP, port).into()).unwrap();
    socket.join_multicast_v4(&GROUP, &HERE_B).unwrap();
    socket.into()
}

/// The same when the port is held by a program that shares it by
/// `SO_REUSEPORT` alone. Before, about half of the sockets alone
/// beside it were given the other network's packets.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn nor_beside_a_program_that_shares_the_port_by_reuse_port_alone() {
    let Some(n) = networks() else { return };
    let mut wrong = Vec::new();
    for port in 6100..6140 {
        let _other = a_program_with_reuse_port_alone(port);
        let open = |here| {
            let socket = net::open_receiver(GROUP, port, here, true).unwrap();
            let wait = Some(Duration::from_millis(20));
            socket.set_read_timeout(wait).unwrap();
            socket
        };
        // Alone beside it, or with a second one in the other network.
        let first = open(HERE_A);
        let second = (port % 2 == 0).then(|| open(HERE_B));
        let [a, b] =
            [(n.a, SENDER_A), (n.b, SENDER_B)].map(|(pid, from)| Device::at(pid, from, 1, 0.0));
        for _ in 0..5 {
            a.socket.send_to(b"A", (GROUP, port)).unwrap();
            b.socket.send_to(b"B", (GROUP, port)).unwrap();
        }
        let heard = (all_heard(&first), second.as_ref().map(all_heard));
        if heard.0 != "AAAAA" || heard.1.is_some_and(|heard| heard != "BBBBB") {
            wrong.push((port, heard.0));
        }
    }
    println!("measured: {} of 40 wrong: {:?}", wrong.len(), wrong.first());
    assert!(wrong.is_empty());
}

fn all_heard(socket: &UdpSocket) -> String {
    let (mut buf, mut heard) = ([0; 8], String::new());
    while let Ok(length) = socket.recv(&mut buf) {
        heard.push_str(std::str::from_utf8(&buf[..length]).unwrap());
    }
    heard
}

/// Runs `ip` with each of `lines`, in one go.
fn ip(lines: &str) {
    use std::io::Write;
    let mut ip = Command::new("ip")
        .args(["-batch", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = ip.stdin.take().unwrap();
    input.write_all(lines.as_bytes()).unwrap();
    drop(input);
    assert!(ip.wait().unwrap().success(), "{lines}");
}

/// A clock that serves on `address`, once it does.
fn serving(address: Ipv4Addr) -> PtpService {
    let mut options = PtpOptions::follow(110);
    options.grandmaster = true;
    options.priority1 = 100;
    let clock = PtpService::start(address, options).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !clock.status().serving() {
        assert!(Instant::now() < until, "does not serve");
        std::thread::sleep(Duration::from_millis(50));
    }
    clock
}

/// How many of 10 Delay_Reqs sent to `to` by unicast (a hybrid follower)
/// from `from` are answered. `pid`: the namespace asked from, or this one.
fn answers(pid: Option<u32>, from: Ipv4Addr, to: Ipv4Addr) -> usize {
    let open = |port| {
        let bind = || {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
            socket.set_reuse_address(true).unwrap();
            socket.bind(&SocketAddrV4::new(from, port).into()).unwrap();
            let wait = Some(Duration::from_millis(200));
            socket.set_read_timeout(wait).unwrap();
            UdpSocket::from(socket)
        };
        match pid {
            Some(pid) => inside(pid, bind),
            None => bind(),
        }
    };
    let (event, general) = (open(0), open(320));
    (0..10u8)
        .filter(|&number| {
            let mut ask = [0u8; 44];
            (ask[0], ask[1], ask[3], ask[4], ask[6]) = (1, 2, 44, 110, 4);
            ask[20..28].fill(0xe5);
            (ask[29], ask[31], ask[32], ask[33]) = (1, number, 1, 0x7f);
            event.send_to(&ask, (to, 319)).unwrap();
            let mut answer = [0u8; 200];
            while let Ok(length) = general.recv(&mut answer) {
                if length >= 54 && answer[0] & 0x0f == 9 && answer[31] == number {
                    return true;
                }
            }
            false
        })
        .count()
}

/// Two clocks that serve, one in each network: each answers the followers
/// that ask it by unicast, whichever was started last. And it answers one
/// on this computer, asking from the other network's address.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn each_clock_answers_who_asks_it_by_unicast() {
    let Some(n) = networks() else { return };
    let _a = serving(HERE_A);
    let alone = (
        answers(Some(n.a), SENDER_A, HERE_A),
        answers(None, HERE_B, HERE_A),
    );
    println!("measured: alone: {alone:?} of 10 answered");
    let _b = serving(HERE_B);
    let both = [
        answers(Some(n.a), SENDER_A, HERE_A),
        answers(Some(n.b), SENDER_B, HERE_B),
    ];
    println!("measured: two clocks: {both:?} of 10 answered");
    assert_eq!((alone, both), ((10, 10), [10, 10]));
}

/// The event socket of another program's PTP server on `interface`, bound
/// to it as ptp4l's is.
fn another_server(interface: &str) -> UdpSocket {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
    socket.set_reuse_address(true).unwrap();
    socket.bind_device(Some(interface.as_bytes())).unwrap();
    let any = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 319);
    socket.bind(&any.into()).unwrap();
    let wait = Some(Duration::from_millis(100));
    socket.set_read_timeout(wait).unwrap();
    socket.into()
}

/// What followers ask by unicast goes to who serves: a service of ours that
/// only follows, though started last, leaves it to another program's server
/// on its interface, and so does one that serves beside it (it may not hear
/// the other). With that server gone it answers, before a service of ours in
/// the other network, and time after time as a better clock comes and goes.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_clock_that_does_not_serve_leaves_what_is_asked_to_the_one_beside_it() {
    let Some(n) = networks() else { return };
    let other = another_server(&n.interface_a);
    // Answered by ours, and given to the other (which hears our Syncs too).
    let others = || {
        while other.recv(&mut [0; 200]).is_ok() {}
        let asked = answers(Some(n.a), SECOND_IN_A, HERE_A);
        let (mut buf, mut heard) = ([0; 200], 0);
        while other.recv(&mut buf).is_ok() {
            heard += u32::from(buf[0] & 0x0f == 1);
        }
        (asked, heard)
    };
    let follows = PtpService::start_with(HERE_A, PtpConfig::follow(110)).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let beside_a_follower = others();
    println!("measured: ours follows: (answered, given to the other) {beside_a_follower:?}");
    drop(follows);

    let ours = serving(HERE_A);
    // Longer than it waits before it looks again.
    std::thread::sleep(Duration::from_secs(11));
    let beside_a_server = others();
    let said = ours.status().another_program;
    println!("measured: ours serves too: {beside_a_server:?}, the other said {said}");
    drop(other);
    std::thread::sleep(Duration::from_secs(11));
    let said = [said, ours.status().another_program];

    let last = PtpService::start_with(HERE_B, PtpConfig::follow(110)).unwrap();
    let ask = || answers(Some(n.a), SECOND_IN_A, HERE_A);
    let until = |serves: bool| {
        let until = Instant::now() + Duration::from_secs(80);
        while ours.status().serving() != serves {
            assert!(Instant::now() < until, "waited for serving {serves}");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut told = vec![ask()];
    for _ in 0..2 {
        let better = inside(n.a, || {
            let mut options = PtpOptions::follow(110);
            options.grandmaster = true;
            options.priority1 = 90;
            PtpService::start(SENDER_A, options).unwrap()
        });
        until(false);
        // Heard for some Announces, it is not waited for as long.
        std::thread::sleep(Duration::from_secs(6));
        told.push(ask());
        drop(better);
        until(true);
        told.push(ask());
    }
    println!("measured: serves, is quiet, serves again: {told:?} of 10 answered");
    drop(last);
    assert_eq!((beside_a_follower, beside_a_server), ((0, 10), (0, 10)));
    assert_eq!(told, [10, 0, 10, 0, 10]);
    assert_eq!(said, [true, false], "whether another PTP program runs here");
}

/// PTP event messages heard in the first network from now on.
fn events_heard(n: &Networks, seconds: u64) -> usize {
    let ear = inside(n.a, || {
        net::open_receiver(Ipv4Addr::new(224, 0, 1, 129), 319, SENDER_A, true).unwrap()
    });
    let (mut buf, mut heard) = ([0; 200], 0);
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        heard += usize::from(ear.recv(&mut buf).is_ok());
    }
    heard
}

/// The interface of a clock that serves is made again within a second (an
/// adapter plugged in again), and its address moves to a new interface
/// beside the old: it listens first, sending nothing, as another may lead the
/// network by now, and then goes on serving, by multicast and by unicast.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn z_a_clock_goes_on_serving_when_its_interface_is_made_again() {
    let Some(n) = networks() else { return };
    let card = &n.interface_a;
    // An address is told of by its own interface only.
    std::fs::write("/proc/sys/net/ipv4/conf/all/arp_ignore", "1").unwrap();
    let make = |name: &str| {
        format!(
            "link add {name} link {card} type macvlan mode bridge\nlink set {name} up\n\
             addr add {HERE_A}/24 dev {name}\n"
        )
    };
    ip(&format!("addr del {HERE_A}/24 dev {card}\n{}", make("one")));
    let clock = serving(HERE_A);
    let mut told = Vec::new();
    for (change, clean) in [
        (format!("link del one\n{}", make("two")), ""),
        (
            format!("addr del {HERE_A}/24 dev two\n{}", make("three")),
            "link del two\n",
        ),
    ] {
        ip(&change);
        // Seen within a second or so; then it listens for 6 s.
        std::thread::sleep(Duration::from_secs(2));
        let listening = events_heard(&n, 3);
        std::thread::sleep(Duration::from_secs(4));
        let events = events_heard(&n, 3);
        // The far end asks for the address anew.
        inside(n.a, || ip("neigh flush dev far\n"));
        let answered = answers(Some(n.a), SENDER_A, HERE_A);
        println!(
            "measured: {listening} event messages while it listens, {events} in 3 s after, \
             {answered} of 10 answered, {} resets, away {}",
            clock.interface_resets(),
            clock.interface_away()
        );
        told.push((
            listening,
            events > 10,
            answered,
            clock.interface_resets(),
            clock.interface_away(),
        ));
        ip(clean);
    }
    drop(clock);
    ip(&format!(
        "link del three\naddr add {HERE_A}/24 dev {card}\n"
    ));
    std::fs::write("/proc/sys/net/ipv4/conf/all/arp_ignore", "0").unwrap();
    assert_eq!(told, [(0, true, 10, 1, false), (0, true, 10, 2, false)]);
}

/// Two interfaces hold the address when the stream is started, and the one
/// the system joined it on goes away: the stream goes on by the other.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn z_a_stream_goes_on_by_the_other_interface_that_holds_its_address() {
    let Some(n) = networks() else { return };
    let mut heard = Vec::new();
    for sources in [&[][..], &[SENDER_A][..]] {
        ip(&format!(
            "link add beside link {} type macvlan mode bridge\nlink set beside up\n\
             addr add {HERE_A}/24 dev beside\n",
            n.interface_a
        ));
        let session = ReceiveSession::start_filtered(
            HERE_A,
            &stream(GROUP),
            None,
            ReceiveOptions::default(),
            DescriptionSource::Fixed,
            sources,
        )
        .unwrap();
        let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
        play(&mut [&mut right], GROUP, 1500);
        let before = session.counts();
        ip("link del beside\n");
        play(&mut [&mut right], GROUP, 4000);
        let after = session.counts().packets - before.packets;
        println!("measured: sources {sources:?}: {before:?}, then {after} of 4000");
        heard.push((
            before.packets > 1400 && before.duplicates == 0,
            after > 2000,
        ));
    }
    assert_eq!(heard, [(true, true); 2]);
}

/// Held to its interface, a session on a stream sent to its own address
/// hears it by either of two interfaces that hold the address, and at once
/// again when the interface is made anew; and never a device of the other
/// network.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn z_a_held_stream_goes_on_by_any_interface_that_holds_its_address() {
    let Some(n) = networks() else { return };
    let card = &n.interface_a;
    let far = |lines: &str| inside(n.a, || ip(lines));
    let make = |name: &str| {
        format!(
            "link add {name} link {card} type macvlan mode bridge\nlink set {name} up\n\
             addr add {HERE_A}/24 dev {name}\n"
        )
    };
    let frames_to = |name: &str| {
        let path = format!("/sys/class/net/{name}/address");
        let card = std::fs::read_to_string(path).unwrap();
        far(&format!(
            "neigh replace {HERE_A} lladdr {} dev far nud permanent\n",
            card.trim()
        ));
    };
    ip(&make("one"));
    let mut taken = Vec::new();
    for name in [card.as_str(), "one"] {
        frames_to(name);
        let heard = held_session();
        let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
        play(&mut [&mut right], HERE_A, 1500);
        taken.push(heard.counts().packets);
    }
    println!("measured: two hold the address: {taken:?} of 1500 by each");

    // Only on `one`, which is made anew as `two` while it plays, a device
    // of the other network sending to the address all the time.
    ip(&format!("addr del {HERE_A}/24 dev {card}\n"));
    inside(n.b, || {
        ip("route add 198.51.100.2/32 dev far src 203.0.113.1\n")
    });
    let heard = held_session();
    let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
    let mut wrong = Device::at(n.b, SENDER_B, 0xB, WRONG);
    play(&mut [&mut right, &mut wrong], HERE_A, 1500);
    let before = heard.counts().packets;
    ip(&format!("link del one\n{}", make("two")));
    frames_to("two");
    play(&mut [&mut right, &mut wrong], HERE_A, 3000);
    let after = heard.counts();
    println!(
        "measured: {before} of 1500, then made anew: {} of 3000, {} left out, {} other senders",
        after.packets - before,
        heard.foreign_packets(),
        after.other_senders
    );
    drop(heard);
    inside(n.b, || ip("route del 198.51.100.2/32 dev far\n"));
    far(&format!("neigh del {HERE_A} dev far\n"));
    ip(&format!("link del two\naddr add {HERE_A}/24 dev {card}\n"));
    assert!(taken.iter().all(|&taken| taken > 1490), "{taken:?}");
    assert!(before > 1490 && after.packets - before > 2850);
    assert_eq!((after.other_senders, after.ssrc_changes), (0, 0));
}

/// The address moves to another interface while the stream plays (a card
/// put in a bridge, as a virtual machine host does), and another program
/// listens there: the stream goes on, also where the port is shared with a
/// program that does so by `SO_REUSEPORT` alone. Named to run last: it
/// changes the first network's interface, and puts it back.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn z_a_stream_goes_on_when_its_address_moves_to_another_interface() {
    let Some(n) = networks() else { return };
    if n.interface_a.starts_with("br-") {
        eprintln!("a bridge cannot be put in a bridge: skipped");
        return;
    }
    let card = &n.interface_a;
    for (sources, others, alone) in [
        (false, true, false),
        (false, false, false),
        (true, false, false),
        (false, false, true),
    ] {
        let _alone = alone.then(|| a_program_with_reuse_port_alone(PORT));
        ip("link add br-new type bridge forward_delay 0\n");
        let heard = match sources {
            false => session(HERE_A, GROUP),
            true => ReceiveSession::start_filtered(
                HERE_A,
                &stream(GROUP),
                None,
                ReceiveOptions::default(),
                DescriptionSource::Fixed,
                &[SENDER_A],
            )
            .unwrap(),
        };
        let mut right = Device::at(n.a, SENDER_A, 0xA, RIGHT);
        play(&mut [&mut right], GROUP, 1500);
        assert!(heard.counts().packets > 1400, "{:?}", heard.counts());
        ip(&format!(
            "link set {card} master br-new\naddr del {HERE_A}/24 dev {card}\n\
             addr add {HERE_A}/24 dev br-new\nlink set br-new up\n"
        ));
        let _other = others.then(|| net::open_receiver(GROUP, PORT, HERE_A, true).unwrap());
        let before = heard.counts().packets;
        play(&mut [&mut right], GROUP, 4000);
        let after = heard.counts().packets - before;
        println!(
            "measured: named {sources}, another program {others}, one with SO_REUSEPORT alone \
             {alone}: {after} of 4000 after it"
        );
        ip(&format!(
            "addr del {HERE_A}/24 dev br-new\nlink set {card} nomaster\nlink del br-new\n\
             addr add {HERE_A}/24 dev {card}\n"
        ));
        assert!(after > 2000, "{after} of 4000 heard");
        drop(heard);
    }
}

// ------------------------------------------------------- feet and the look

/// A PTP clock in the namespace of `pid`: Announces, and one-step Syncs that
/// are `ahead_ns` ahead of this computer's local clock, until dropped.
struct PtpSender {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for PtpSender {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn ptp_sender(pid: u32, from: Ipv4Addr, id: u8, priority1: u8, ahead_ns: i64) -> PtpSender {
    use anyway_stream::proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};
    let socket = inside(pid, || net::open_sender(from, 1, 0).unwrap());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::spawn(move || {
        let clock = ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, id]);
        let header = |message_type, sequence_id, log_interval| Header {
            message_type,
            domain: 110,
            flags: 8,
            correction: 0,
            source: PortIdentity { clock, port: 1 },
            sequence_id,
            log_interval,
        };
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: clock,
            steps_removed: 0,
            time_source: 0x20,
        };
        for n in 0u16.. {
            if stopped.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let to = |port| SocketAddrV4::new(ptp::MULTICAST, port);
            if n % 8 == 0 {
                let said = header(ptp::ANNOUNCE, n / 8, 0);
                let bytes = ptp::write(&said, &Message::Announce(announce)).unwrap();
                let _ = socket.send_to(&bytes, to(ptp::GENERAL_PORT));
            }
            let origin_ns = net::local_now_ns() + ahead_ns;
            let sync = ptp::write(&header(ptp::SYNC, n, -3), &Message::Sync { origin_ns });
            let _ = socket.send_to(&sync.unwrap(), to(ptp::EVENT_PORT));
            std::thread::sleep(Duration::from_millis(125));
        }
    });
    PtpSender { stop }
}

fn looked_at(look: &PtpLook) -> Vec<LeaderSeen> {
    let until = Instant::now() + Duration::from_secs(12);
    while !look.done() {
        assert!(Instant::now() < until, "the look does not end");
        std::thread::sleep(Duration::from_millis(20));
    }
    look.leaders()
}

const AHEAD: i64 = 1_800_000_000_000_000_000;

/// The look on each foot sees its own network's leader and its time, sends no
/// PTP message, and takes nothing from a clock that serves beside it.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn the_look_tells_the_two_networks_leaders_and_sends_nothing() {
    let Some(n) = networks() else { return };
    let feet = [HERE_A, HERE_B].map(|address| Foot::at(address).unwrap());
    // Whatever this computer sends to PTP's group, heard in both networks.
    let heard = [(n.a, SENDER_A), (n.b, SENDER_B)].map(|(pid, address)| {
        [319, 320].map(|port| {
            inside(pid, || {
                net::open_receiver(anyway_stream::proto::ptp::MULTICAST, port, address, true)
                    .unwrap()
            })
        })
    });
    let _site = ptp_sender(n.a, SENDER_A, 1, 128, AHEAD);
    let _device = ptp_sender(n.b, SENDER_B, 2, 249, AHEAD - 3_200_000_000);
    let looks = feet.each_ref().map(|foot| PtpLook::start(foot).unwrap());
    let seen = looks.each_ref().map(looked_at);
    println!("measured: {seen:?}");
    let [home, there] = seen.map(|mut leaders| {
        assert_eq!(leaders.len(), 1);
        leaders.remove(0)
    });
    assert_eq!((home.port.clock.0[7], there.port.clock.0[7]), (1, 2));
    let jump = home.ahead_of(&there).unwrap();
    println!("measured: the jump is {} ns off", jump - 3_200_000_000);
    assert!((jump - 3_200_000_000).abs() < 1_000_000, "{jump}");
    let joiner = anyway_stream::proto::ptp::ClockIdentity([2; 8]);
    assert_eq!(home.against(joiner, &there), Winner::Home);
    let mut ours = 0;
    for socket in heard.iter().flatten() {
        let mut buf = [0; 200];
        while let Ok((_, from)) = socket.recv_from(&mut buf) {
            let own = [HERE_A, HERE_B].map(std::net::IpAddr::V4);
            ours += usize::from(own.contains(&from.ip()));
        }
    }
    assert_eq!(ours, 0, "the look sent PTP messages");
}

#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn the_look_takes_nothing_from_a_clock_that_serves_beside_it() {
    let Some(n) = networks() else { return };
    let ours = serving(HERE_A);
    let _look = PtpLook::start(&Foot::at(HERE_A).unwrap()).unwrap();
    let _other = PtpLook::start(&Foot::at(HERE_B).unwrap()).unwrap();
    assert_eq!(answers(Some(n.a), SECOND_IN_A, HERE_A), 10);
    drop(ours);
}

/// A device in each network with one address: each is reached through its own
/// foot, whatever the routing table says.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn a_description_is_fetched_from_the_device_of_the_networks_own() {
    let Some(n) = networks() else { return };
    // `rtsp://SENDER_A` is in both; the system's own way leads to the first.
    let [mut a, mut b] = [(n.a, "first"), (n.b, "second")].map(|(pid, name)| {
        let listener = inside(pid, || {
            std::net::TcpListener::bind((SENDER_A, 8554)).unwrap()
        });
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut times = 0;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 1000]);
                let answer = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{name}",
                    name.len()
                );
                let _ = stream.write_all(answer.as_bytes());
                times += 1;
                if times == 2 {
                    break;
                }
            }
        });
        name
    });
    let url = format!("rtsp://{SENDER_A}:8554/by-id/1");
    let wait = Duration::from_secs(2);
    let through = |address| {
        let foot = Foot::at(address).unwrap();
        ravenna::describe_url_through(&foot, &url, wait)
    };
    let plain = ravenna::describe_url(&url, wait).unwrap();
    let fetched = [through(HERE_A).unwrap(), through(HERE_B).unwrap()];
    println!("measured: no foot named {plain:?}, through each {fetched:?}");
    assert_eq!(plain, a);
    assert_eq!(fetched, [std::mem::take(&mut a), std::mem::take(&mut b)]);
    let foot = Foot::at(HERE_B).unwrap();
    let error = ravenna::describe_url_through(&foot, "rtsp://desk/x", wait).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

/// Its interface taken away and made again under the same address, the look
/// begins anew and hears it.
#[test]
#[ignore = "needs namespaces: scripts/two-networks.sh"]
fn z_the_look_goes_on_when_its_interface_is_made_again() {
    let Some(n) = networks() else { return };
    let address = Ipv4Addr::new(192, 0, 2, 2);
    let far = Ipv4Addr::new(192, 0, 2, 1);
    let make = || {
        let peer = n.a;
        ip(&format!(
            "link add look type veth peer name look-far netns {peer}\n\
             addr add {address}/24 dev look\nlink set look up"
        ));
        inside(peer, || {
            ip(&format!(
                "addr add {far}/24 dev look-far\nlink set look-far up"
            ))
        });
    };
    make();
    let first = ptp_sender(n.a, far, 7, 128, AHEAD);
    let look = PtpLook::start(&Foot::at(address).unwrap()).unwrap();
    assert_eq!(looked_at(&look).len(), 1);
    drop(first);
    ip("link del look");
    make();
    let _second = ptp_sender(n.a, far, 8, 128, AHEAD);
    std::thread::sleep(Duration::from_secs(1));
    let leaders = looked_at(&look);
    ip("link del look");
    assert_eq!(leaders.len(), 1);
    assert_eq!(leaders[0].port.clock.0[7], 8);
}

// ------------------------------------------------- a port that leads there

#[cfg(feature = "test-hooks")]
mod leads {
    use super::*;
    use anyway_stream::clock::ClockModel;
    use anyway_stream::leading_port::{LeadConfig, LeadState, LeadWhy};
    use anyway_stream::ptp_service::LeadingPort;

    /// Home's grandmaster, in the first network.
    fn site(n: &Networks) -> PtpService {
        inside(n.a, || {
            let mut config = PtpOptions::follow(110);
            config.grandmaster = true;
            config.priority1 = 90;
            PtpService::start(SENDER_A, config).unwrap()
        })
    }

    fn until(what: &str, seconds: u64, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(seconds);
        while !done() {
            assert!(Instant::now() < end, "waited for: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn lead(home: &PtpService) -> LeadingPort {
        let foot = Foot::at(HERE_B).unwrap();
        home.lead_on_for_test(&foot, LeadConfig::default()).unwrap()
    }

    fn apart(a: ClockModel, b: ClockModel) -> i64 {
        let now = net::local_now_ns();
        a.ptp_ns(now) - b.ptp_ns(now)
    }

    /// A clock in the second network follows home's grandmaster through this
    /// computer, one step further, and has its time; one that leads there
    /// does not move the time here.
    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn the_second_network_gets_the_firsts_time() {
        let Some(n) = networks() else { return };
        let site = site(&n);
        let home = PtpService::start_with(HERE_A, PtpConfig::follow(110)).unwrap();
        let port = lead(&home);
        let there = inside(n.b, || {
            PtpService::start_with(SENDER_B, PtpConfig::follow(110)).unwrap()
        });
        until("home's lock", 20, || home.status().locked());
        // Nothing before the lock has stood for 16 s.
        let from = Instant::now();
        while from.elapsed() < Duration::from_secs(15) {
            assert_eq!(there.receive_counts().received, 0);
            std::thread::sleep(Duration::from_millis(50));
        }
        until("a lock there", 20, || there.status().locked());
        let followed = there.status().follower.announce.unwrap();
        assert_eq!(followed.grandmaster, site.status().identity);
        assert_eq!((followed.steps_removed, followed.clock_accuracy), (1, 0xfe));
        std::thread::sleep(Duration::from_secs(5));
        let off = apart(there.clock().unwrap(), site.clock().unwrap());
        println!("measured: {off} ns from the first network's clock");
        assert!(off.abs() < 1_000_000, "{off}");

        // A better clock there, with another time: quiet, and home stays.
        let before = apart(home.clock().unwrap(), site.clock().unwrap());
        let better = ptp_sender(n.b, SENDER_B, 7, 1, 1_000_000_000);
        until("quiet", 10, || port.status().state == LeadState::Quiet);
        std::thread::sleep(Duration::from_secs(3));
        let after = apart(home.clock().unwrap(), site.clock().unwrap());
        println!("measured: home {before} ns off, and {after} with it");
        assert!((after - before).abs() < 200_000, "{before} {after}");
        assert_eq!(home.status().grandmaster(), Some(site.status().identity));
        drop(better);
        until("giving again", 15, || {
            port.status().state == LeadState::Giving
        });
        // Its last packet leaves within a moment of the end.
        port.end();
        std::thread::sleep(Duration::from_millis(100));
        // Its own Delay_Reqs, heard back, are not counted.
        let heard = || {
            let counts = there.receive_counts();
            counts.announces_heard + counts.syncs_heard + counts.follow_ups_heard
        };
        let before = heard();
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(heard(), before);
    }

    /// Who asks by unicast is answered by the port of its own network, though
    /// both have one UDP port.
    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn each_of_the_two_ports_answers_its_own_network() {
        let Some(n) = networks() else { return };
        let ours = serving(HERE_A);
        let port = lead(&ours);
        until("giving", 40, || port.status().state == LeadState::Giving);
        assert_eq!(port.status().why, LeadWhy::OwnTime);
        // Longer than the service takes to see whether it is alone.
        std::thread::sleep(Duration::from_secs(11));
        let told = [
            answers(Some(n.a), SECOND_IN_A, HERE_A),
            answers(Some(n.b), SENDER_B, HERE_B),
        ];
        println!("measured: {told:?} of 10 answered in each");
        assert_eq!(told, [10, 10]);
        assert!(!ours.status().another_program);
        assert_eq!(port.from_elsewhere(), 0);
        // Without the service there is no clock to give the time of.
        drop(ours);
        until("off", 1, || port.status().state == LeadState::Off);
        assert_eq!(answers(Some(n.b), SENDER_B, HERE_B), 0);
    }

    /// As long as it gives no time, what is asked by unicast reaches the
    /// clock beside it on that interface, as it does without the port.
    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn while_it_gives_nothing_it_takes_no_unicast_from_a_clock_beside_it() {
        let Some(n) = networks() else { return };
        let beside = serving(HERE_B);
        // Nobody leads home: there is no time to give.
        let home = PtpService::start_with(HERE_A, PtpConfig::follow(110)).unwrap();
        let ask = || answers(Some(n.b), SENDER_B, HERE_B);
        let mut told = vec![ask()];
        let port = lead(&home);
        told.push(ask());
        until("the look's end", 10, || {
            port.status().state != LeadState::Looking
        });
        assert_ne!(port.status().state, LeadState::Giving);
        told.push(ask());
        drop(port);
        println!("measured: answered, of 10: before, looking, after the look {told:?}");
        assert_eq!(told, [10, 10, 10]);
        drop(beside);
    }

    /// `on_link_only` holds in the second network too: a better clock from
    /// beyond its subnets is not heard, and with the flag off it is.
    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn on_link_only_is_kept_in_the_second_network() {
        let Some(n) = networks() else { return };
        let _site = site(&n);
        for on_link_only in [true, false] {
            let mut config = PtpConfig::follow(110);
            config.on_link_only = on_link_only;
            let home = PtpService::start_with(HERE_A, config).unwrap();
            let port = lead(&home);
            until("giving", 60, || port.status().state == LeadState::Giving);
            // That address is in the second network too, in no subnet of ours
            // there.
            let _far = ptp_sender(n.b, SENDER_A, 7, 1, 1_000_000_000);
            std::thread::sleep(Duration::from_secs(6));
            let state = port.status().state;
            println!(
                "measured: on_link_only {on_link_only}: {state:?}, {} not heard",
                port.from_elsewhere()
            );
            let want = if on_link_only {
                LeadState::Giving
            } else {
                LeadState::Quiet
            };
            assert_eq!(state, want);
            assert_eq!(port.from_elsewhere() > 0, on_link_only);
        }
    }

    /// Its interface taken away and made again, it looks and gives again.
    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn z_it_goes_on_when_its_interface_is_made_again() {
        let Some(n) = networks() else { return };
        let (address, far) = (Ipv4Addr::new(192, 0, 2, 2), Ipv4Addr::new(192, 0, 2, 1));
        let make = || {
            let peer = n.b;
            ip(&format!(
                "link add lead type veth peer name lead-far netns {peer}\n\
                 addr add {address}/24 dev lead\nlink set lead up"
            ));
            inside(peer, || {
                ip(&format!(
                    "addr add {far}/24 dev lead-far\nlink set lead-far up"
                ))
            });
        };
        make();
        let ours = serving(HERE_A);
        let foot = Foot::at(address).unwrap();
        let port = ours.lead_on_for_test(&foot, LeadConfig::default()).unwrap();
        until("giving", 40, || port.status().state == LeadState::Giving);
        ip("link del lead");
        until("no cable", 5, || port.status().why == LeadWhy::NoCable);
        make();
        until("giving again", 15, || {
            port.status().state == LeadState::Giving
        });
        assert_ne!(port.foot().index, foot.index);
        let answered = answers(Some(n.b), far, address);
        // Another address in its subnet, as from a DHCP server, and back: it
        // goes on. With the first address of a subnet the kernel takes away
        // the others too, unless `promote_secondaries` is set (systemd sets
        // it on some systems, on others it is not): hence the last line.
        let moved = Ipv4Addr::new(192, 0, 2, 77);
        let change = |from: Ipv4Addr, to: Ipv4Addr| {
            ip(&format!(
                "addr add {to}/24 dev lead\naddr del {from}/24 dev lead\n\
                 addr replace {to}/24 dev lead"
            ))
        };
        for promote in ["0", "1"] {
            for conf in ["all", "lead"] {
                let path = format!("/proc/sys/net/ipv4/conf/{conf}/promote_secondaries");
                // `all` counts too: 0 there, so that the interface's decides.
                let value = if conf == "all" { "0" } else { promote };
                std::fs::write(path, value).unwrap();
            }
            change(address, moved);
            until("the new address", 5, || port.foot().address == moved);
            std::thread::sleep(Duration::from_secs(2));
            assert_eq!(port.status().state, LeadState::Giving);
            assert_eq!(answers(Some(n.b), far, moved), 10);
            change(moved, address);
            until("its own address", 5, || port.foot().address == address);
        }
        // In another subnet it is off, and back in its own it looks again.
        ip(&format!(
            "addr del {address}/24 dev lead\naddr add 192.0.2.130/25 dev lead"
        ));
        until("off", 5, || port.status().state == LeadState::Off);
        ip(&format!(
            "addr del 192.0.2.130/25 dev lead\naddr add {address}/24 dev lead"
        ));
        until("giving a third time", 20, || {
            port.status().state == LeadState::Giving
        });
        ip("link del lead");
        assert_eq!(answered, 10);
    }

    /// Two networks led have one time. One whose sending hangs, and one that
    /// is given up, change nothing in the other.
    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn z_several_networks_get_one_time_and_one_that_hangs_holds_up_none() {
        let Some(n) = networks() else { return };
        let (address, far) = (Ipv4Addr::new(192, 0, 2, 2), Ipv4Addr::new(192, 0, 2, 1));
        let peer = n.b;
        ip(&format!(
            "link add lead type veth peer name lead-far netns {peer}\n\
             addr add {address}/24 dev lead\nlink set lead up"
        ));
        let _site = site(&n);
        let home = PtpService::start_with(HERE_A, PtpConfig::follow(110)).unwrap();
        let [second, third] = inside(peer, || {
            ip(&format!(
                "addr add {far}/24 dev lead-far\nlink set lead-far up"
            ));
            [SENDER_B, far].map(|at| PtpService::start_with(at, PtpConfig::follow(110)).unwrap())
        });
        let port = lead(&home);
        let foot = Foot::at(address).unwrap();
        let other = home.lead_on_for_test(&foot, LeadConfig::default()).unwrap();
        assert_eq!([&port, &other].map(|p| p.status().port.port), [2, 3]);
        until("locks in both", 60, || {
            second.status().locked() && third.status().locked()
        });
        std::thread::sleep(Duration::from_secs(5));
        let off = apart(second.clock().unwrap(), third.clock().unwrap());
        println!("measured: the two networks led are {off} ns apart");
        assert!(off.abs() < 500_000, "{off}");
        let leads = home.leads();
        assert_eq!((leads.ports.len(), leads.asked.len()), (2, 0));

        // Each send in the third network takes 3 s.
        let syncs = |service: &PtpService| service.receive_counts().syncs_heard;
        other.end_sends_late_for_test(3_000_000_000);
        std::thread::sleep(Duration::from_secs(3));
        let before = [syncs(&second), syncs(&third)];
        std::thread::sleep(Duration::from_secs(10));
        let heard = [syncs(&second) - before[0], syncs(&third) - before[1]];
        println!("measured: Syncs in 10 s, the other one's sending hangs: {heard:?}");
        assert!((78..=82).contains(&heard[0]) && heard[1] < 10, "{heard:?}");
        assert!(second.status().locked());

        drop(other);
        assert_eq!(home.leads().ports.len(), 1);
        assert!(home.keeps_paths_for_test());
        let before = syncs(&second);
        std::thread::sleep(Duration::from_secs(5));
        assert!((38..=42).contains(&(syncs(&second) - before)));
        // Led again, it has its number again.
        let again = home.lead_on_for_test(&foot, LeadConfig::default()).unwrap();
        assert_eq!(again.status().port.port, 3);
        // With another setting it is refused: what is asked once has one.
        drop(again);
        let mut asks = LeadConfig::default();
        asks.comes_back = anyway_stream::leading_port::ComesBack::Ask;
        assert!(home.lead_on_for_test(&foot, asks).is_err());
        drop(port);
        assert!(!home.keeps_paths_for_test());
        ip("link del lead");
    }

    #[test]
    #[ignore = "needs namespaces: scripts/two-networks.sh"]
    fn where_it_cannot_lead_it_says_so() {
        let Some(_n) = networks() else { return };
        let home = PtpService::start_with(HERE_A, PtpConfig::follow(110)).unwrap();
        let config = LeadConfig::default;
        // Its own interface; a link not known to be wired; twice.
        let own = Foot::at(HERE_A).unwrap();
        assert!(home.lead_on_for_test(&own, config()).is_err());
        let foot = Foot::at(HERE_B).unwrap();
        assert!(home.lead_on(&foot, config()).is_err());
        let first = home.lead_on_for_test(&foot, config()).unwrap();
        assert!(home.lead_on_for_test(&foot, config()).is_err());
        drop(first);
        assert!(home.lead_on_for_test(&foot, config()).is_ok());
    }
}
