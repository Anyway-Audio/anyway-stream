// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A computer that starts before its network: a RAVENNA browser through a
//! DNS server is started with no way there, says so once, and finds its
//! session when the interface has come up. And a session that a real dnsmasq
//! has in its own settings is found.
//!
//! Linux only, ignored by default, and only in a network namespace of its
//! own (`unshare`, `nsenter`, `ip`): nothing reaches a real network.
//!
//! ```sh
//! cargo test -p anyway-stream --test ravenna_dns_late --no-run
//! unshare -rn cargo test -p anyway-stream --test ravenna_dns_late -- \
//!   --ignored --nocapture --exact a_browser_started_before_its_network_finds_its_session
//! unshare -rn cargo test -p anyway-stream --test ravenna_dns_late -- \
//!   --ignored --nocapture --exact a_session_in_a_real_dnsmasq_is_found   # needs dnsmasq
//! ```
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyway_dns::{Message, Name, Record, RecordData};
use anyway_stream::ravenna::{RavennaBrowser, RavennaEvent};

const SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5300);
const ROLE: &str = "ANYWAY_STREAM_DNS_LATE_SERVER";

/// The DNS server and the device, in the other namespace: what the test
/// below starts. By itself it does nothing.
#[test]
#[ignore = "part of the test below"]
fn the_server() {
    if std::env::var_os(ROLE).is_none() {
        return;
    }
    let sdp = "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=Mix\r\nt=0 0\r\nm=audio 5004 RTP/AVP 98\r\n\
        c=IN IP4 239.1.2.3/8\r\na=rtpmap:98 L24/48000/2\r\na=ptime:1\r\n\
        a=ts-refclk:ptp=IEEE1588-2008:00-00-00-FF-FE-00-00-01:0\r\na=mediaclk:direct=0\r\n";
    // (Its address comes later, with the interface.)
    let rtsp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 8554)).unwrap();
    std::thread::spawn(move || {
        for stream in rtsp.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| !l.unwrap().is_empty()) {}
            let head = "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp";
            let length = sdp.len();
            write!(stream, "{head}\r\nContent-Length: {length}\r\n\r\n{sdp}").unwrap();
        }
    });
    let name = |text: &str| Name::new(text).unwrap();
    let mix = name("Mix._rtsp._tcp.example.com");
    let records = [
        Record::new(
            name("_ravenna_session._sub._rtsp._tcp.example.com"),
            60,
            RecordData::Ptr(mix.clone()),
        ),
        Record::new(
            mix,
            60,
            RecordData::Srv {
                priority: 0,
                weight: 0,
                port: 8554,
                target: name("desk.example.com"),
            },
        ),
        Record::new(
            name("desk.example.com"),
            60,
            RecordData::A(Ipv4Addr::new(192, 0, 2, 1)),
        ),
    ];
    let dns = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, SERVER.port())).unwrap();
    println!("ready");
    let mut buf = [0; 2048];
    while let Ok((length, from)) = dns.recv_from(&mut buf) {
        let mut m = Message::parse(&buf[..length]).unwrap();
        (m.response, m.edns) = (true, None);
        let of = records.iter().filter(|r| m.questions[0].answered_by(r));
        m.answers = of.cloned().collect();
        dns.send_to(&m.write().unwrap(), from).unwrap();
    }
}

/// The other computer: a namespace with [`the_server`] in it. It ends when
/// this is dropped.
struct Other(Child);

impl Other {
    fn start() -> Other {
        let mut child = Command::new("unshare")
            .arg("-n")
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--nocapture", "--exact", "the_server"])
            .env(ROLE, "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
        while !said.next().expect("it began").unwrap().contains("ready") {}
        Other(child)
    }

    /// A cable between the two.
    fn connect(&mut self) {
        let pid = self.0.id();
        run(&format!(
            "ip link add late0 type veth peer name eth0 netns {pid}
             nsenter --net=/proc/{pid}/ns/net sh -ec 'ip addr add 192.0.2.1/24 dev eth0; ip link set eth0 up'
             ip addr add 192.0.2.2/24 dev late0; ip link set late0 up"
        ));
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn in_a_namespace_of_its_own() {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap();
    // (Its heading, or nothing at all.)
    assert!(
        routes.lines().count() <= 1,
        "not in a namespace of its own: this machine has a network"
    );
}

fn run(command: &str) {
    let done = Command::new("sh").args(["-ec", command]).status();
    assert!(done.unwrap().success(), "{command}");
}

#[test]
#[ignore = "needs a network namespace of its own"]
fn a_browser_started_before_its_network_finds_its_session() {
    in_a_namespace_of_its_own();
    let browser = RavennaBrowser::start_with_server(SERVER, "example.com")
        .expect("it starts without a network");
    // Said, and once, though it asks again and again.
    let mut events = Vec::new();
    let from = Instant::now();
    while from.elapsed() < Duration::from_secs(5) {
        events.extend(browser.next_event());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        matches!(events.as_slice(), [RavennaEvent::ServerUnreachable { server, .. }] if *server == SERVER),
        "{events:?}"
    );

    // The network comes, with the server and the device behind it.
    let mut other = Other::start();
    other.connect();
    let (up, mut reached) = (Instant::now(), false);
    let session = loop {
        // (The list is asked for at least every half minute.)
        assert!(up.elapsed() < Duration::from_secs(40), "never found");
        match browser.next_event() {
            Some(RavennaEvent::ServerReachable { .. }) => reached = true,
            Some(RavennaEvent::Added(session)) => break session,
            Some(event) => panic!("{event:?}"),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    println!(
        "found {:.1} s after the network came",
        up.elapsed().as_secs_f32()
    );
    assert!(reached);
    assert_eq!((session.name.as_str(), session.streams.len()), ("Mix", 1));
}

/// dnsmasq as it comes gives the names of its own settings a time to live of
/// 0. That was taken for "gone", and nothing was found.
#[test]
#[ignore = "needs dnsmasq, and a network namespace of its own"]
fn a_session_in_a_real_dnsmasq_is_found() {
    in_a_namespace_of_its_own();
    let mut other = Other::start();
    other.connect();
    let net = format!("--net=/proc/{}/ns/net", other.0.id());
    let mut dnsmasq = Command::new("nsenter")
        .args([net.as_str(), "dnsmasq", "--no-daemon", "--conf-file=/dev/null"])
        .args(["--no-resolv", "--no-hosts", "--user=root", "--group=root", "--pid-file="])
        .args(["--port=5301", "--listen-address=192.0.2.1", "--bind-interfaces"])
        .arg("--local=/site.example/")
        .arg("--ptr-record=_ravenna_session._sub._rtsp._tcp.site.example,Mix._rtsp._tcp.site.example")
        .arg("--srv-host=Mix._rtsp._tcp.site.example,desk.site.example,8554")
        .arg("--host-record=desk.site.example,192.0.2.1")
        .spawn()
        .expect("nsenter is installed");
    let server = SocketAddrV4::new(*SERVER.ip(), 5301);
    let browser = RavennaBrowser::start_with_server(server, "site.example").unwrap();
    let from = Instant::now();
    let mut events = Vec::new();
    // Found, and still there when the list has been asked for again.
    while from.elapsed() < Duration::from_secs(20) {
        events.extend(browser.next_event());
        std::thread::sleep(Duration::from_millis(20));
    }
    let running = dnsmasq.try_wait().unwrap().is_none();
    dnsmasq.kill().unwrap();
    dnsmasq.wait().unwrap();
    assert!(running, "dnsmasq ended: is it installed?");
    let [RavennaEvent::Added(session)] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(session.streams.len(), 1);
}
