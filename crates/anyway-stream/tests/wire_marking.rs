// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What only the wire shows: the DSCP marking of this library's own PTP
//! and media packets, and the IGMP messages the system sends for its
//! joins, captured off a veth pair.
//!
//! - AES67-2023 clause 6.2, Table 1: the clock class (Announce, Sync,
//!   Follow_Up, Delay_Req, Delay_Resp and the three peer delay messages)
//!   at EF (46); media (RTP) at AF41 (34); every other PTP message (here,
//!   management answers) and discovery (SAP) at DF (0). SMPTE ST 2059-2
//!   clause 6.9 asks 46 of event messages and the same or lower of
//!   general ones.
//! - AES67-2023 clause 10.2 (and ST 2110-10 clause 6.5): IGMPv3 (RFC
//!   3376) where supported, started in that mode, for any-source and
//!   source-specific joins alike, and IGMPv2 (RFC 2236) once a version 2
//!   querier is heard; a join for every group used, PTP's included.
//!
//! The IGMP messages are the system's, not this library's: what is shown
//! is that this library's joins make Linux send them. macOS and Windows
//! are not covered.
//!
//! Linux only, built only with the `test-hooks` feature, ignored by
//! default, and each test does nothing unless
//! `ANYWAY_STREAM_WIRE_TESTS=ADDRESS_A,ADDRESS_B` names the two ends of a
//! veth pair whose ends are in two network namespaces of the test's own,
//! and `ANYWAY_STREAM_WIRE_PEER` the command that runs a program in the
//! first end's namespace (`nsenter -t PID -n`, say); the test itself runs
//! in the second end's. `scripts/wire-marking.sh` makes both, without
//! privilege where the system allows user namespaces, and CI runs it.
//!
//! Two namespaces, not one: between two ends in one namespace the system
//! carries unicast over loopback, never the pair, and (measured on Linux
//! 7.3) hands a multicast datagram that crossed the pair to the socket
//! that sent it when that socket is bound to the destination port, as a
//! PTP clock's is, and not to the other end's.
//!
//! The first end's part (the serving clock, the stream's sender, the
//! IGMPv2 querier) is this test binary run again there (`peer_child`),
//! told what to do line by line. PTP is served on PTP's own group and
//! ports (which need root in the namespace), on domain 110, never 0, and
//! so any address outside the documentation ranges of RFC 5737 is
//! refused: a real network is never served.

#![cfg(target_os = "linux")]

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::net::{self, LinkKind};
use anyway_stream::proto::ptp::management::{self, action, id, Management, Tlv};
use anyway_stream::proto::ptp::{self, ClockIdentity, PortIdentity};
use anyway_stream::ptp_service::{DelayMechanism, PtpConfig, PtpService, TestNetwork};
use anyway_stream::send_session::{SendConfig, SendSession, Tone};

/// The PTP domain the test clocks run in: never 0.
const DOMAIN: u8 = 110;
const EVENT_PORT: u16 = 319;
const GENERAL_PORT: u16 = 320;
const EF: u8 = 46;
const AF41: u8 = 34;
const DF: u8 = 0;
const IGMP: u8 = 2;
const UDP: u8 = 17;
/// All IGMPv3-capable routers (RFC 3376 clause 4.2.14).
const IGMP_V3_ROUTERS: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 22);

/// One test at a time: they share the pair, and the second leaves its
/// end in IGMPv2 mode.
static PAIR: Mutex<()> = Mutex::new(());

/// The two ends' addresses and the lock on the pair, or `None` (said)
/// when the variable is not set.
fn pair() -> Option<(Ipv4Addr, Ipv4Addr, MutexGuard<'static, ()>)> {
    let Ok(value) = env_alias::var("ANYWAY_STREAM_WIRE_TESTS") else {
        eprintln!("skipped: set ANYWAY_STREAM_WIRE_TESTS=ADDRESS_A,ADDRESS_B (a veth pair)");
        return None;
    };
    let ends: Vec<Ipv4Addr> = value
        .split(',')
        .map(|a| a.trim().parse().expect("an IPv4 address"))
        .collect();
    assert_eq!(ends.len(), 2, "two addresses, the pair's two ends");
    for end in &ends {
        let [a, b, c, _] = end.octets();
        assert!(
            matches!((a, b, c), (192, 0, 2) | (198, 51, 100) | (203, 0, 113)),
            "refusing {end}: these tests serve PTP on PTP's own group and ports, so they run \
             only on a veth pair with documentation addresses (RFC 5737), never a real network"
        );
    }
    let guard = PAIR.lock().unwrap_or_else(|e| e.into_inner());
    Some((ends[0], ends[1], guard))
}

const CHILD: &str = "ANYWAY_STREAM_WIRE_CHILD";

/// The first end's part, in its namespace: this test binary again,
/// running [`peer_child`], told what to do a line at a time.
struct Peer {
    child: std::process::Child,
    to: std::process::ChildStdin,
    from: BufReader<std::process::ChildStdout>,
}

impl Peer {
    fn start() -> Peer {
        let prefix = env_alias::var("ANYWAY_STREAM_WIRE_PEER").expect(
            "set ANYWAY_STREAM_WIRE_PEER to the command that runs a program in the first \
             end's namespace",
        );
        let mut words = prefix.split_whitespace();
        let mut command = Command::new(words.next().expect("a command"));
        let mut child = command
            .args(words)
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "peer_child", "--nocapture"])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the first end's part starts");
        let to = child.stdin.take().unwrap();
        let from = BufReader::new(child.stdout.take().unwrap());
        Peer { child, to, from }
    }

    /// Tells it to do `what` and waits until it has; what it said of it.
    fn tell(&mut self, what: &str) -> String {
        writeln!(self.to, "{what}").expect("the first end's part is running");
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.from.read_line(&mut line).unwrap();
            assert_ne!(read, 0, "the first end's part ended during {what:?}");
            // The test harness's own lines are passed over.
            if let Some(said) = line.trim_end().strip_prefix("peer: ") {
                let done = said
                    .strip_prefix("ok")
                    .unwrap_or_else(|| panic!("the first end's part, told {what:?}, said: {said}"));
                return done.trim().to_string();
            }
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Not a test of its own: the first end's part, started there by the
/// others ([`Peer`]). Does nothing unless started by them. Told, a line
/// at a time on standard input: `serve e2e` or `serve p2p` (a clock
/// serving, answered once it serves), `stop` (that clock ends), `send`
/// (a stream for 2.5 s, with its SAP announcement) and `query` (one
/// IGMPv2 general query).
#[test]
#[ignore = "run by the other tests in this file in the first end's namespace"]
fn peer_child() {
    if std::env::var(CHILD).is_err() {
        return;
    }
    let Some((a, _, _pair)) = pair() else { return };
    let mut server: Option<PtpService> = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let said = match line.trim() {
            what @ ("serve e2e" | "serve p2p") => {
                let mut serving = PtpConfig::serve_if_alone(DOMAIN);
                serving.delay_mechanism = Some(if what.ends_with("p2p") {
                    DelayMechanism::P2P
                } else {
                    DelayMechanism::E2E
                });
                let clock = clock(a, serving, 0x10);
                wait_until("the clock on the first end serves", 30, || {
                    clock.status().serving()
                });
                let warning = clock.dscp_warning().map(str::to_string);
                server = Some(clock);
                format!("ok {warning:?}")
            }
            "stop" => {
                server = None;
                "ok".to_string()
            }
            what @ ("send" | "send largest" | "send largest whole") => {
                let mut config = SendConfig::new("wire marking test", 2);
                config.destination = Some(MEDIA_GROUP);
                // The first report leaves within 3.1 s.
                config.multicast_reports = what == "send";
                let ms = if what == "send" { 3_500 } else { 2_500 };
                if what != "send" {
                    // 1,440 bytes of audio, the most this library sends.
                    config.channels = 80;
                    config.frames_per_packet = 6;
                    config.fragments = what == "send largest";
                }
                let channels = usize::from(config.channels);
                let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
                let mut sender =
                    SendSession::open(a, config, None, model).expect("the sender opens");
                let mut tone = Tone::new(1000.0, -20.0, 48_000, channels);
                let began = Instant::now();
                while began.elapsed() < Duration::from_millis(ms) {
                    sender.send_next(&mut tone);
                }
                format!(
                    "ok {} {:?}",
                    sender.announced(),
                    sender.dscp_warning().map(str::to_string)
                )
            }
            "query" => {
                let querier = socket2::Socket::new(
                    socket2::Domain::IPV4,
                    socket2::Type::RAW,
                    Some(socket2::Protocol::from(i32::from(IGMP))),
                )
                .expect("a raw socket (root in the namespace)");
                querier.set_multicast_if_v4(&a).unwrap();
                querier.set_multicast_ttl_v4(1).unwrap();
                let all_systems = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 1), 0);
                querier
                    .send_to(&v2_general_query(), &all_systems.into())
                    .unwrap();
                "ok".to_string()
            }
            other => format!("unknown: {other}"),
        };
        println!("peer: {said}");
    }
    drop(server);
}

/// Where the first end's stream goes.
const MEDIA_GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 250, 77);

/// An IPv4 datagram seen on the interface.
#[derive(Debug, Clone)]
struct Packet {
    /// Sent by this end, not arrived at it.
    outgoing: bool,
    /// The DS field's codepoint (the top six bits of the second octet).
    dscp: u8,
    /// The two ECN bits below it.
    ecn: u8,
    /// The IP header's flags: don't fragment, and more fragments or an
    /// offset (a fragment).
    dont_fragment: bool,
    fragment: bool,
    /// The datagram's length with its IP header.
    length: usize,
    ttl: u8,
    protocol: u8,
    source: Ipv4Addr,
    destination: Ipv4Addr,
    /// The IP header's options.
    options: Vec<u8>,
    /// What follows the IP header.
    payload: Vec<u8>,
}

impl Packet {
    fn read(bytes: &[u8], outgoing: bool) -> Option<Packet> {
        let header = usize::from(*bytes.first()? & 0x0f) * 4;
        if bytes[0] >> 4 != 4 || header < 20 || bytes.len() < header {
            return None;
        }
        let total = usize::from(u16::from_be_bytes([bytes[2], bytes[3]])).min(bytes.len());
        Some(Packet {
            outgoing,
            dscp: bytes[1] >> 2,
            ecn: bytes[1] & 3,
            dont_fragment: bytes[6] & 0x40 != 0,
            fragment: u16::from_be_bytes([bytes[6] & 0x3f, bytes[7]]) != 0,
            length: total,
            ttl: bytes[8],
            protocol: bytes[9],
            source: Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]),
            destination: Ipv4Addr::new(bytes[16], bytes[17], bytes[18], bytes[19]),
            options: bytes[20..header].to_vec(),
            payload: bytes.get(header..total)?.to_vec(),
        })
    }

    /// The UDP datagram's ports and data, if it is one.
    fn udp(&self) -> Option<(u16, u16, &[u8])> {
        if self.protocol != UDP || self.payload.len() < 8 {
            return None;
        }
        let p = &self.payload;
        Some((
            u16::from_be_bytes([p[0], p[1]]),
            u16::from_be_bytes([p[2], p[3]]),
            &p[8..],
        ))
    }

    /// The PTP message type, of a datagram to or from a PTP port in the
    /// test's domain.
    fn ptp(&self) -> Option<u8> {
        let (from, to, data) = self.udp()?;
        let ports = [EVENT_PORT, GENERAL_PORT];
        if !(ports.contains(&to) || ports.contains(&from)) || data.len() < 34 {
            return None;
        }
        (data[1] & 0x0f == 2 && data[4] == DOMAIN).then_some(data[0] & 0x0f)
    }

    /// The IGMP message's type, if it is one.
    fn igmp(&self) -> Option<u8> {
        (self.protocol == IGMP).then(|| self.payload.first().copied())?
    }

    /// The group records of an IGMPv3 membership report (RFC 3376 clause
    /// 4.2): each record's type, group and sources.
    fn v3_records(&self) -> Vec<(u8, Ipv4Addr, Vec<Ipv4Addr>)> {
        let p = &self.payload;
        if self.igmp() != Some(0x22) || p.len() < 8 {
            return Vec::new();
        }
        let count = usize::from(u16::from_be_bytes([p[6], p[7]]));
        let address = |b: &[u8]| Ipv4Addr::new(b[0], b[1], b[2], b[3]);
        let mut records = Vec::new();
        let mut at = 8;
        for _ in 0..count {
            let Some(head) = p.get(at..at + 8) else { break };
            let sources = usize::from(u16::from_be_bytes([head[2], head[3]]));
            let end = at + 8 + 4 * sources;
            let Some(list) = p.get(at + 8..end) else {
                break;
            };
            records.push((
                head[0],
                address(&head[4..8]),
                list.chunks(4).map(address).collect(),
            ));
            at = end + 4 * usize::from(head[1]);
        }
        records
    }
}

/// A capture of every IPv4 datagram on one interface, both ways, from
/// when it starts: a packet socket (`AF_PACKET`), as tcpdump opens.
struct Capture {
    seen: Arc<Mutex<Vec<Packet>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// On the interface that holds `address`.
    fn start(address: Ipv4Addr) -> Capture {
        let name = net::interfaces()
            .into_iter()
            .find(|(_, a)| *a == address)
            .unwrap_or_else(|| panic!("no interface holds {address}"))
            .0;
        let c_name = std::ffi::CString::new(name.clone()).unwrap();
        // SAFETY: a NUL-terminated name that outlives the call.
        let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        assert_ne!(index, 0, "no index for {name}");
        // Every protocol: a socket for one protocol is given arrivals
        // only, and the departures are wanted too.
        let protocol = (libc::ETH_P_ALL as u16).to_be();
        let ipv4 = (libc::ETH_P_IP as u16).to_be();
        // SAFETY: plain socket call; the result is checked.
        let fd = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM, i32::from(protocol)) };
        assert!(
            fd >= 0,
            "a packet socket on {name}: {} (needs root in the namespace)",
            std::io::Error::last_os_error()
        );
        // SAFETY: `fd` is a socket just opened and owned by nothing else.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: an all-zero sockaddr_ll is valid.
        let mut to: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        to.sll_family = libc::AF_PACKET as u16;
        to.sll_protocol = protocol;
        to.sll_ifindex = index as i32;
        let wait = libc::timeval {
            tv_sec: 0,
            tv_usec: 50_000,
        };
        // SAFETY: `to` and `wait` are valid for the lengths given.
        unsafe {
            let bound = libc::bind(
                socket.as_raw_fd(),
                (&raw const to).cast(),
                std::mem::size_of::<libc::sockaddr_ll>() as u32,
            );
            assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const wait).cast(),
                std::mem::size_of::<libc::timeval>() as u32,
            );
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (into, stopped) = (seen.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stopped.load(Ordering::Relaxed) {
                // SAFETY: an all-zero sockaddr_ll is valid.
                let mut from: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
                let mut length = std::mem::size_of::<libc::sockaddr_ll>() as u32;
                // SAFETY: the buffer and the address are valid for the
                // lengths given.
                let n = unsafe {
                    libc::recvfrom(
                        socket.as_raw_fd(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                        0,
                        (&raw mut from).cast(),
                        &mut length,
                    )
                };
                if n <= 0 || from.sll_protocol != ipv4 {
                    continue;
                }
                let outgoing = from.sll_pkttype == libc::PACKET_OUTGOING;
                if let Some(packet) = Packet::read(&buf[..n as usize], outgoing) {
                    into.lock().unwrap().push(packet);
                }
            }
        });
        Capture {
            seen,
            stop,
            thread: Some(thread),
        }
    }

    /// Every packet so far that `wanted` takes.
    fn all(&self, wanted: impl Fn(&Packet) -> bool) -> Vec<Packet> {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|p| wanted(p)).cloned().collect()
    }

    /// Waits until a packet `wanted` takes has been seen, for at most
    /// `seconds`; the first such.
    fn wait_for(&self, what: &str, seconds: u64, wanted: impl Fn(&Packet) -> bool) -> Packet {
        let until = Instant::now() + Duration::from_secs(seconds);
        loop {
            if let Some(packet) = self.all(&wanted).into_iter().next() {
                return packet;
            }
            assert!(
                Instant::now() < until,
                "not seen on the wire within {seconds} s: {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Forgets what was seen so far.
    fn clear(&self) {
        self.seen.lock().unwrap().clear();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A test clock on PTP's own group and ports, on a pair's end.
fn clock(interface: Ipv4Addr, mut config: PtpConfig, identity: u8) -> PtpService {
    assert!(
        env_alias::var("ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK").is_ok_and(|v| v == "1"),
        "set ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1 too: the pair is not loopback"
    );
    config.identity = Some(ClockIdentity([identity; 8]));
    let network = TestNetwork {
        group: ptp::MULTICAST,
        event_port: EVENT_PORT,
        general_port: GENERAL_PORT,
        // A veth end's kind reads as unknown, which serving refuses.
        link: Some(LinkKind::Wired),
    };
    PtpService::start_for_test(interface, config, network)
        .expect("the test clock starts (ports 319 and 320 need root in the namespace)")
}

/// Waits, for at most `seconds`, until `done`.
fn wait_until(what: &str, seconds: u64, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < until, "not within {seconds} s: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Every packet of `packets` is marked `dscp`, with no ECN bit set, and
/// there is at least one.
#[track_caller]
fn all_marked(what: &str, packets: &[Packet], dscp: u8) {
    assert!(!packets.is_empty(), "no {what} was captured");
    for packet in packets {
        assert_eq!(
            (packet.dscp, packet.ecn),
            (dscp, 0),
            "{what} from {} to {}: DSCP {} where {dscp} is asked ({} captured)",
            packet.source,
            packet.destination,
            packet.dscp,
            packets.len()
        );
    }
}

/// The first end's clock serving and one following it on the second
/// end, under `mechanism`; the follower, once it is locked.
fn followed(
    peer: &mut Peer,
    a: Ipv4Addr,
    b: Ipv4Addr,
    mechanism: DelayMechanism,
    capture: &Capture,
) -> PtpService {
    let how = match mechanism {
        DelayMechanism::P2P => "serve p2p",
        _ => "serve e2e",
    };
    let mut following = PtpConfig::follow(DOMAIN);
    following.delay_mechanism = Some(mechanism);
    // No warning that its marking was refused.
    assert_eq!(peer.tell(how), "None");
    let follower = clock(b, following, 0xe0);
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let status = follower.status();
        if !status.serving() && status.locked() {
            return follower;
        }
        assert!(
            Instant::now() < until,
            "the clock on the second end did not lock within 60 s ({} PTP datagrams arrived \
             at it from the first, {} left it; {:?}): {status:?}",
            capture
                .all(|p| !p.outgoing && p.source == a && p.ptp().is_some())
                .len(),
            capture.all(|p| p.outgoing && p.ptp().is_some()).len(),
            follower.receive_counts(),
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// AES67-2023 clause 6.2 (6.2-2, 6.2-3, 6.2-4, 6.2-6), Table 1, and ST
/// 2059-2 clause 6.9 (59-22), on the wire: every clock-class PTP message
/// this library sends, event and general, carries DSCP 46; a management
/// answer 0; RTP 34, and its RTCP (6.2-9); SAP 0. And clause 10.2 (10.2-6): the follower's end
/// asked for PTP's group by IGMP.
#[test]
#[ignore = "needs a veth pair across two namespaces: scripts/wire-marking.sh"]
fn ptp_media_and_discovery_carry_the_dscp_of_aes67_table_1_on_the_wire() {
    let Some((a, b, _pair)) = pair() else { return };
    let capture = Capture::start(b);
    let mut peer = Peer::start();

    // The delay request-response mechanism: Announce, Sync, Follow_Up,
    // Delay_Req and Delay_Resp.
    let follower = followed(&mut peer, a, b, DelayMechanism::E2E, &capture);
    let ptp_join = capture.wait_for("an IGMP report for PTP's group", 5, |p| {
        p.outgoing && p.v3_records().iter().any(|r| r.1 == ptp::MULTICAST)
    });
    assert_eq!(ptp_join.destination, IGMP_V3_ROUTERS);
    capture.wait_for("a Delay_Resp", 20, |p| p.ptp() == Some(ptp::DELAY_RESP));

    // A management GET from the second end to the serving clock's own
    // address, answered there by unicast.
    let manager = UdpSocket::bind((b, 0)).unwrap();
    let me = PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x77]),
        port: 1,
    };
    let request = management::write(&Management {
        header: ptp::Header {
            message_type: ptp::MANAGEMENT,
            domain: DOMAIN,
            flags: 0,
            correction: 0,
            source: me,
            sequence_id: 7,
            log_interval: management::LOG_INTERVAL_NONE,
        },
        target: PortIdentity::ALL,
        starting_boundary_hops: 0,
        boundary_hops: 0,
        action: action::GET,
        tlv: Tlv::Management {
            id: id::DEFAULT_DATA_SET,
            data: &[],
        },
    })
    .unwrap();
    let answered = |p: &Packet| {
        !p.outgoing && p.source == a && p.destination == b && p.ptp() == Some(ptp::MANAGEMENT)
    };
    let began = Instant::now();
    while capture.all(answered).is_empty() {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "no management answer"
        );
        manager
            .send_to(&request, SocketAddrV4::new(a, GENERAL_PORT))
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
    }

    // A stream from the first end: RTP, and its SAP announcement.
    let sent = peer.tell("send");
    let (announced, warning) = sent.split_once(' ').expect("two words");
    assert!(
        announced.parse::<u64>().unwrap() >= 1,
        "no SAP announcement"
    );
    assert_eq!(warning, "None");
    assert_eq!(follower.dscp_warning(), None);
    std::thread::sleep(Duration::from_millis(200));

    let from = |end: Ipv4Addr, kind: u8| {
        capture.all(move |p| p.source == end && p.outgoing == (end == b) && p.ptp() == Some(kind))
    };
    // The clock class (Table 1), each from the end that sends it.
    all_marked("Announce", &from(a, ptp::ANNOUNCE), EF);
    all_marked("Sync", &from(a, ptp::SYNC), EF);
    all_marked("Follow_Up", &from(a, ptp::FOLLOW_UP), EF);
    all_marked("Delay_Req", &from(b, ptp::DELAY_REQ), EF);
    // To PTP's group, never to the leader's own address (SMPTE ST 2059-2
    // 6.10.2, IEEE 1588-2019 9.5.11.1).
    let asked = from(b, ptp::DELAY_REQ);
    assert!(
        asked.iter().all(|p| p.destination == ptp::MULTICAST),
        "a Delay_Req that is not multicast"
    );
    all_marked("Delay_Resp", &from(a, ptp::DELAY_RESP), EF);
    // "All other IEEE 1588 messages": best effort.
    all_marked("management answer", &from(a, ptp::MANAGEMENT), DF);
    // An Announce sent after the answer is at 46 again: the answer's
    // marking is its own.
    let announces = from(a, ptp::ANNOUNCE).len();
    wait_until("an Announce after the management answer", 5, || {
        from(a, ptp::ANNOUNCE).len() > announces
    });
    all_marked("Announce", &from(a, ptp::ANNOUNCE), EF);
    // Media and discovery.
    let rtp = capture.all(|p| {
        p.source == a && p.destination == MEDIA_GROUP && p.udp().is_some_and(|u| u.1 == 5004)
    });
    assert!(rtp.len() > 1500, "{} RTP packets captured", rtp.len());
    all_marked("RTP", &rtp, AF41);
    let rtcp = capture.all(|p| {
        p.source == a && p.destination == MEDIA_GROUP && p.udp().is_some_and(|u| u.1 == 5005)
    });
    all_marked("RTCP", &rtcp, AF41);
    assert!(rtcp.iter().all(|p| p.ttl == rtp[0].ttl), "RTCP goes as far");
    let sap = capture.all(|p| p.source == a && p.udp().is_some_and(|u| u.1 == 9875));
    all_marked("SAP", &sap, DF);
    // PTP stays on its link: a time to live of 1 on every PTP datagram.
    // (Sent from PTP's ports: the manager's question above is not the
    // library's.)
    let all_ptp = capture.all(|p| {
        p.ptp().is_some()
            && p.udp()
                .is_some_and(|u| [EVENT_PORT, GENERAL_PORT].contains(&u.0))
    });
    assert!(
        all_ptp.iter().all(|p| p.ttl == 1),
        "a PTP time to live over 1"
    );
    // IEEE 1588-2019 C.6: no IPv4 options.
    assert!(
        all_ptp.iter().all(|p| p.options.is_empty()),
        "a PTP datagram with IPv4 options"
    );
    drop(follower);
    peer.tell("stop");

    // The peer delay mechanism: its three messages, both ways.
    capture.clear();
    let follower = followed(&mut peer, a, b, DelayMechanism::P2P, &capture);
    wait_until("the peer delay messages from each end", 20, || {
        [a, b].iter().all(|end| {
            !from(*end, ptp::PDELAY_RESP_FOLLOW_UP).is_empty()
                && !from(*end, ptp::PDELAY_REQ).is_empty()
        })
    });
    for end in [a, b] {
        all_marked("Pdelay_Req", &from(end, ptp::PDELAY_REQ), EF);
        all_marked("Pdelay_Resp", &from(end, ptp::PDELAY_RESP), EF);
        all_marked(
            "Pdelay_Resp_Follow_Up",
            &from(end, ptp::PDELAY_RESP_FOLLOW_UP),
            EF,
        );
    }
    all_marked("Announce", &from(a, ptp::ANNOUNCE), EF);
    all_marked("Sync", &from(a, ptp::SYNC), EF);
    drop(follower);
    peer.tell("stop");
}

/// AES67-2023 6.1 (6.1-3) and ST 2110-10 6.3, on the wire: the largest
/// media packet this library sends leaves an interface of the usual 1,500
/// bytes whole; with DF set when fragments are not allowed, so that no
/// router cuts it either.
#[test]
#[ignore = "needs a veth pair across two namespaces: scripts/wire-marking.sh"]
fn the_largest_media_packet_leaves_whole_and_with_df_under_strict() {
    let Some((a, b, _pair)) = pair() else { return };
    let member = net::open_receiver(MEDIA_GROUP, 5004, b, false).unwrap();
    let capture = Capture::start(b);
    let mut peer = Peer::start();
    for (what, dont_fragment) in [("send largest", false), ("send largest whole", true)] {
        capture.clear();
        peer.tell(what);
        std::thread::sleep(Duration::from_millis(200));
        let media = capture.all(|p| p.source == a && p.destination == MEDIA_GROUP);
        assert!(media.len() > 10_000, "{} packets", media.len());
        for packet in &media {
            assert_eq!(packet.length, 1_480);
            assert!(!packet.fragment, "{packet:?}");
            assert_eq!(packet.dont_fragment, dont_fragment, "{what}");
        }
    }
    drop(member);
}

/// The Router Alert option (RFC 2113), which every IGMP message of
/// versions 2 and 3 carries (RFC 2236 clause 2; RFC 3376 clause 4).
const ROUTER_ALERT: [u8; 4] = [0x94, 0x04, 0x00, 0x00];

// IGMPv3 group record types (RFC 3376 clause 4.2.12).
const MODE_IS_INCLUDE: u8 = 1;
const CHANGE_TO_INCLUDE: u8 = 3;
const CHANGE_TO_EXCLUDE: u8 = 4;
const ALLOW_NEW_SOURCES: u8 = 5;

/// An IGMPv2 general query (RFC 2236 clause 2), answers within a second.
fn v2_general_query() -> [u8; 8] {
    let mut query = [0x11, 10, 0, 0, 0, 0, 0, 0];
    let sum = !u16::from_be_bytes([query[0], query[1]]);
    query[2..4].copy_from_slice(&sum.to_be_bytes());
    query
}

/// AES67-2023 clause 10.2 (10.2-2, 10.2-3, 10.2-4) and ST 2110-10 clause
/// 6.5 (10-15), on the wire: with no querier heard, this library's
/// any-source join makes the system send an IGMPv3 report that changes
/// the group to exclude nothing, its source-specific join one that
/// includes the source alone, and leaving sends the report that undoes
/// the join; once an IGMPv2 querier is heard, the membership is reported
/// in version 2. Named to run last on a pair (tests run in name order):
/// the end stays in version 2 mode for minutes after.
#[test]
#[ignore = "needs a veth pair across two namespaces: scripts/wire-marking.sh"]
fn the_systems_joins_are_reported_in_igmp_v3_and_in_v2_once_a_v2_querier_is_heard() {
    let Some((a, b, _pair)) = pair() else { return };
    let capture = Capture::start(b);
    let report = |p: &Packet, kinds: &[u8], group: Ipv4Addr, sources: &[Ipv4Addr]| {
        p.outgoing
            && p.source == b
            && p.v3_records()
                .iter()
                .any(|(kind, g, s)| kinds.contains(kind) && *g == group && s == sources)
    };
    let well_formed = |p: &Packet| {
        assert_eq!(p.destination, IGMP_V3_ROUTERS, "RFC 3376 clause 4.2.14");
        assert_eq!(p.ttl, 1, "RFC 3376 clause 4");
        assert_eq!(p.options, ROUTER_ALERT, "RFC 3376 clause 4");
    };

    // Any source: the group's filter changes to exclude nothing.
    let any = Ipv4Addr::new(239, 69, 250, 81);
    let listener = net::open_receiver(any, 5004, b, true).expect("joins");
    let joined = capture.wait_for("an IGMPv3 report of the any-source join", 5, |p| {
        report(p, &[CHANGE_TO_EXCLUDE], any, &[])
    });
    well_formed(&joined);
    // No version 1 or 2 report with it: the end started in version 3.
    let older = capture.all(|p| p.outgoing && matches!(p.igmp(), Some(0x12 | 0x16)));
    assert!(older.is_empty(), "{older:?}");

    // One source: the group includes it alone.
    let specific = Ipv4Addr::new(239, 69, 250, 82);
    let (from_a, how) = net::open_receiver_from(specific, 5004, b, true, &[a]).expect("joins");
    assert!(how.source_specific, "{how:?}");
    let joined = capture.wait_for("an IGMPv3 report of the source-specific join", 5, |p| {
        report(
            p,
            &[ALLOW_NEW_SOURCES, CHANGE_TO_INCLUDE, MODE_IS_INCLUDE],
            specific,
            &[a],
        )
    });
    well_formed(&joined);
    // Never reported for any source.
    let widened = capture.all(|p| report(p, &[CHANGE_TO_EXCLUDE], specific, &[]));
    assert!(widened.is_empty(), "{widened:?}");

    // Leaving: the any-source group goes back to including nothing.
    drop(listener);
    let left = capture.wait_for("an IGMPv3 report of the leave", 5, |p| {
        report(p, &[CHANGE_TO_INCLUDE], any, &[])
    });
    well_formed(&left);
    drop(from_a);

    // A version 2 querier appears on the other end.
    let kept = Ipv4Addr::new(239, 69, 250, 83);
    let _listener = net::open_receiver(kept, 5004, b, true).expect("joins");
    capture.wait_for("an IGMPv3 report of the third join", 5, |p| {
        report(p, &[CHANGE_TO_EXCLUDE], kept, &[])
    });
    capture.clear();
    let mut peer = Peer::start();
    let began = Instant::now();
    let in_v2 = |p: &Packet| p.outgoing && p.source == b && p.igmp() == Some(0x16);
    while capture.all(in_v2).is_empty() {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "no IGMPv2 report after a version 2 query"
        );
        peer.tell("query");
        std::thread::sleep(Duration::from_millis(1200));
    }
    // A version 2 report (RFC 2236 clause 2.2), sent to the group itself
    // (clause 9), for the group still joined; nothing in version 3 since.
    let reports = capture.all(in_v2);
    let ours = reports
        .iter()
        .find(|p| p.payload.get(4..8) == Some(&kept.octets()[..]))
        .unwrap_or_else(|| panic!("no version 2 report for {kept}: {reports:?}"));
    assert_eq!(ours.destination, kept);
    assert_eq!(ours.ttl, 1);
    assert_eq!(ours.options, ROUTER_ALERT);
    let after = capture.all(|p| p.outgoing && p.igmp() == Some(0x22));
    assert!(
        after.is_empty(),
        "version 3 after a version 2 query: {after:?}"
    );
}
