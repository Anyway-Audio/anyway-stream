// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use std::sync::atomic::AtomicU16;

use super::*;

#[test]
fn every_state_is_read_as_written_and_says_its_receiver() {
    let states = [
        KeepAliveState::Listening,
        KeepAliveState::Reporting,
        KeepAliveState::MachineOnly,
        KeepAliveState::Unheard,
        KeepAliveState::Stopped(StopReason::Silent),
        KeepAliveState::Stopped(StopReason::Goodbye),
        KeepAliveState::Stopped(StopReason::Refused),
        KeepAliveState::Stopped(StopReason::Absent),
        KeepAliveState::Stopped(StopReason::NeverHeard),
    ];
    let to = Ipv4Addr::new(192, 0, 2, 9);
    for (n, state) in states.into_iter().enumerate() {
        assert_eq!(state.word(), n as u64);
        assert_eq!(KeepAliveState::from_word(state.word()), state);
        let words = state.describe(to);
        assert!(words.contains("192.0.2.9"), "{words}");
        assert_eq!(words.starts_with("stopped"), state.is_stopped());
    }
}

#[test]
fn reports_leave_as_far_apart_as_rfc_3550_has_it() {
    let mut sum = 0;
    for _ in 0..1000 {
        let wait = report_interval_ns();
        assert!((2_050_000_000..=6_160_000_000).contains(&wait), "{wait}");
        sum += wait / 1000;
    }
    assert!((3_900_000_000..4_300_000_000).contains(&sum), "{sum}");
}

#[test]
fn the_ntp_time_is_the_wall_clocks() {
    let ntp = ntp_now();
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let read = (ntp >> 32) as f64 + (ntp & 0xffff_ffff) as f64 / 4_294_967_296.0;
    let want = (unix.as_secs() + 2_208_988_800) as f64 + f64::from(unix.subsec_nanos()) / 1e9;
    assert!((read - want).abs() < 1.0, "{read} {want}");
}

#[test]
fn a_name_for_rtcp_is_random_hex() {
    let (one, two): ([u8; 24], [u8; 24]) = (random_cname(), random_cname());
    assert_ne!(one, two);
    assert!(one.iter().all(u8::is_ascii_hexdigit));
}

/// A receiver of this crate's on loopback, or something else that a test
/// writes: the packets that a watcher lets through and what it says.
struct Sending {
    watcher: Watcher,
    media: UdpSocket,
    to: SocketAddrV4,
    sequence: u16,
}

impl Sending {
    fn start(to: SocketAddrV4, policy: KeepAlive) -> Sending {
        let here = Ipv4Addr::LOCALHOST;
        let watcher = Watcher::start(here, to, policy, true, 48_000, 1_000_000).unwrap();
        let media = UdpSocket::bind((here, 0)).unwrap();
        watcher.sends_from(&media);
        Sending {
            watcher,
            media,
            to,
            sequence: 0,
        }
    }

    fn packet(&mut self) -> bool {
        if !self.watcher.admits() {
            return false;
        }
        let mut packet = [0u8; 300];
        packet[..2].copy_from_slice(&[0x80, 97]);
        packet[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        packet[8..12].copy_from_slice(&0x0102_0304u32.to_be_bytes());
        self.sequence = self.sequence.wrapping_add(1);
        self.media
            .send_to(&packet, self.to)
            .expect("no error of an earlier one");
        self.watcher.sent(&packet, local_now_ns());
        true
    }

    /// Sends a packet every 10 ms until `done` or for `most`: how long.
    fn until(
        &mut self,
        most: Duration,
        done: impl Fn(KeepAliveStatus) -> bool,
    ) -> Option<Duration> {
        let (began, reader) = (std::time::Instant::now(), self.watcher.reader());
        while began.elapsed() < most {
            self.packet();
            if done(reader.status()) {
                return Some(began.elapsed());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

/// Each stream to a machine is counted there while it lasts: how long two
/// refusals belong together goes by it.
#[test]
fn a_machine_knows_how_many_streams_are_sent_to_it() {
    // An address no other test sends to.
    let (here, there) = (Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 77, 0, 1));
    let machine = machine_at(here, there);
    let count = || locked(&machine).streams();
    let start = |port| {
        let to = SocketAddrV4::new(there, port);
        Watcher::start(here, to, KeepAlive::Stop, false, 48_000, 1_000_000).unwrap()
    };
    assert_eq!(count(), 0);
    let (one, two) = (start(5004), start(5006));
    assert_eq!(count(), 2);
    drop(one);
    assert_eq!(count(), 1);
    drop(two);
    assert_eq!(count(), 0);
}

/// Two free ports in a row, on loopback.
pub(crate) fn two_ports() -> u16 {
    // Each pair once, and none that a system gives by itself: another test
    // that runs beside this one would have the second port.
    static NEXT: AtomicU16 = AtomicU16::new(21000);
    (0..100)
        .find_map(|_| {
            let port = NEXT.fetch_add(2, Ordering::Relaxed);
            UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).ok()?;
            UdpSocket::bind((Ipv4Addr::LOCALHOST, port + 1)).ok()?;
            Some(port)
        })
        .expect("two free ports")
}

#[test]
fn the_two_ends_find_each_other_and_a_goodbye_ends_it() {
    let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, two_ports());
    let receiver = || {
        let media = UdpSocket::bind(to).unwrap();
        let reporter = reporter::Reporter::start(*to.ip(), to, vec![*to.ip()], 48_000).unwrap();
        (reporter, media)
    };
    let first = receiver();
    let mut sending = Sending::start(to, KeepAlive::Stop);
    let reports = |s: KeepAliveStatus| s.state == KeepAliveState::Reporting;
    let found = sending.until(Duration::from_secs(10), reports);
    // The first report leaves with the first packet and is answered at once.
    assert!(
        found.expect("reports") < Duration::from_secs(3),
        "{found:?}"
    );
    assert!(sending.watcher.reader().status().last_sign_ns.is_some());
    // The program ends: 5 s later so does the stream.
    drop(first);
    let stopped = sending
        .until(Duration::from_secs(20), |s| s.state.is_stopped())
        .expect("stopped");
    assert!(
        stopped > Duration::from_secs(4) && stopped < Duration::from_secs(8),
        "{stopped:?}"
    );
    assert!(sending.watcher.stopped());
    // Back: it goes on.
    let _second = receiver();
    let back = sending
        .until(Duration::from_secs(10), reports)
        .expect("back");
    assert!(back < Duration::from_secs(5), "{back:?}");
}

/// Two receivers of one stream overlap, as when a program opens the new one
/// before it closes the old: not a packet is missing.
#[test]
fn a_receiver_that_takes_over_before_the_first_closes_has_the_stream() {
    let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, two_ports());
    let _media = UdpSocket::bind(to).unwrap();
    let start = || reporter::Reporter::start(*to.ip(), to, vec![*to.ip()], 48_000).unwrap();
    let first = start();
    let mut sending = Sending::start(to, KeepAlive::Stop);
    let reports = |s: KeepAliveStatus| s.state == KeepAliveState::Reporting;
    sending
        .until(Duration::from_secs(10), reports)
        .expect("reports");
    let _second = start();
    let stopped = |s: KeepAliveStatus| s.state.is_stopped();
    assert_eq!(sending.until(Duration::from_secs(2), stopped), None);
    drop(first);
    assert_eq!(sending.until(Duration::from_secs(12), stopped), None);
    assert!(reports(sending.watcher.reader().status()));
}

/// Streams to one machine share what they learn of it, and forget it with
/// the last of them.
#[test]
fn a_machine_is_known_to_all_its_streams_and_to_no_others() {
    let (here, there) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
    let one = machine_at(here, there);
    assert!(Arc::ptr_eq(&one, &machine_at(here, there)));
    assert!(!Arc::ptr_eq(&one, &machine_at(there, here)));
    drop(one);
    machine_at(there, here);
    let left = locked(&MACHINES);
    assert!(!left
        .iter()
        .any(|(from, to, _)| (*from, *to) == (here, there)));
}

/// What a forger can write without seeing our reports changes nothing.
#[test]
fn forged_reports_are_answered_with_nothing_but_our_own_report() {
    let port = two_ports();
    let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let _media = UdpSocket::bind(to).unwrap();
    let theirs = UdpSocket::bind((Ipv4Addr::LOCALHOST, port + 1)).unwrap();
    theirs
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut sending = Sending::start(to, KeepAlive::Watch);
    let reader = sending.watcher.reader();
    let mut buffer = [0u8; 1500];
    let (mut back_to, mut got) = (None, 0);
    let began = std::time::Instant::now();
    while began.elapsed() < Duration::from_secs(5) {
        sending.packet();
        if let Ok((length, from)) = theirs.recv_from(&mut buffer) {
            assert!(Compound::read(&buffer[..length])
                .unwrap()
                .sender_info()
                .is_some());
            back_to = Some(from);
            got += 1;
        }
        let Some(from) = back_to else { continue };
        for (about, last_sr) in [(0x0102_0304, 0), (0x0102_0304, 0x5555_5555), (1, 1)] {
            let mut block = crate::proto::rtcp::ReportBlock::new(about);
            block.last_sr = last_sr;
            let mut out = [0; MAX_BYTES];
            for goodbye in [false, true] {
                let mut report = Outgoing::new(3, b"forged").about(&block);
                if goodbye {
                    report = report.goodbye();
                }
                let length = report.write(&mut out);
                theirs.send_to(&out[..length], from).unwrap();
            }
        }
    }
    assert_ne!(reader.status().state, KeepAliveState::Reporting);
    // One a second at most, however many came.
    assert!((1..=7).contains(&got), "{got}");
}

/// Reports whose source port changes each time, as a NAT may have it: the
/// address counts, and what the report proves.
#[test]
fn a_receiver_whose_port_changes_is_heard_from_every_port() {
    let port = two_ports();
    let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let _media = UdpSocket::bind(to).unwrap();
    let theirs = UdpSocket::bind((Ipv4Addr::LOCALHOST, port + 1)).unwrap();
    theirs
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut sending = Sending::start(to, KeepAlive::Stop);
    let reader = sending.watcher.reader();
    let (mut signs, mut ports) = (Vec::new(), Vec::new());
    let mut buffer = [0u8; 1500];
    let began = std::time::Instant::now();
    while signs.len() < 3 {
        assert!(began.elapsed() < Duration::from_secs(40), "{signs:?}");
        sending.packet();
        let Ok((length, from)) = theirs.recv_from(&mut buffer) else {
            continue;
        };
        let asked = Compound::read(&buffer[..length]).unwrap();
        let mut block = crate::proto::rtcp::ReportBlock::new(asked.from());
        block.last_sr = asked.sender_info().unwrap().middle();
        let mut out = [0; MAX_BYTES];
        let length = Outgoing::new(3, b"nat").about(&block).write(&mut out);
        // Kept open, so that no port comes twice.
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        other.send_to(&out[..length], from).unwrap();
        ports.push(other);
        std::thread::sleep(3 * TICK);
        let status = reader.status();
        assert_eq!(status.state, KeepAliveState::Reporting);
        signs.push(status.last_sign_ns.unwrap());
    }
    assert!(signs.is_sorted_by(|a, b| a < b), "{signs:?}");
}

#[test]
fn a_stopped_stream_says_what_it_waits_for() {
    let mut status = KeepAliveStatus {
        state: KeepAliveState::Stopped(StopReason::Refused),
        last_sign_ns: None,
        stops: 1,
        can_ping: true,
        next_look_ns: None,
    };
    let to = Ipv4Addr::new(192, 0, 2, 9);
    let waits = "goes on when it is heard";
    assert!(status.describe(to).ends_with(waits));
    status.next_look_ns = Some(local_now_ns() + 31_500_000_000);
    let words = status.describe(to);
    assert!(words.ends_with("Looks again in 32 s"), "{words}");
    status.next_look_ns = Some(local_now_ns() - 1);
    assert!(status.describe(to).ends_with(waits));
    status.state = KeepAliveState::Reporting;
    assert_eq!(status.describe(to), status.state.describe(to));
}

/// With no reports to send, a stream that is stopped looks all the same: a
/// look waits for a report that had its time, sent or not.
#[test]
fn without_reports_a_look_is_not_held_back() {
    let here = Ipv4Addr::LOCALHOST;
    let to = SocketAddrV4::new(here, two_ports());
    let watcher = Watcher::start(here, to, KeepAlive::Stop, false, 48_000, 1_000_000).unwrap();
    let now = local_now_ns();
    watcher.shared.media.write([7, now as u64, 1, 100]);
    let mut watch = Watch::new(watcher.shared.clone(), KeepAlive::Stop, false, 48_000);
    watch.report(now);
    assert!(watch.rtcp.is_none(), "none is sent");
    assert_eq!(watch.judge.reports_sent(), 1);
}
