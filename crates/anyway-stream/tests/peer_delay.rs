// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The peer delay mechanism (IEEE 1588-2008 11.4; 1588-2019 11.4) through
//! `PtpService` on real sockets, on loopback only, in domain 110:
//!
//! - two of this program's clocks on P2P ports, one serving and one
//!   following, in this process, on a group and ports of their own (no
//!   privilege needed): `ANYWAY_STREAM_PTP_TESTS=1`;
//! - this program's clock against linuxptp's `ptp4l -P` (peer delay,
//!   software stamps, on `lo`), each way, read back with `pmc`, on PTP's
//!   own groups (224.0.1.129, 224.0.0.107) and ports: `ANYWAY_STREAM_PTP4L_TESTS=1`,
//!   in a network namespace of its own only (CI's container; on a
//!   laptop, as below), never beside a running ptp4l and never on a real
//!   network. `ptp4l` runs with `free_running 1`: it never sets this
//!   machine's clock.
//!
//! Built only with the `test-hooks` feature, ignored by default. With its
//! variable set a test fails, never skips, when what it needs is missing.
//!
//! ```sh
//! ANYWAY_STREAM_PTP_TESTS=1 cargo test -p anyway-stream --features test-hooks \
//!   --test peer_delay -- --ignored --nocapture two_clocks
//! cargo test -p anyway-stream --features test-hooks --test peer_delay --no-run
//! unshare -rn sh -c 'ip link set lo up; ANYWAY_STREAM_PTP4L_TESTS=1 \
//!   cargo test -p anyway-stream --features test-hooks --test peer_delay -- \
//!   --ignored --nocapture --test-threads=1 ptp4l'
//! ```

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::Ipv4Addr;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyway_stream::net::{local_now_ns, LinkKind};
use anyway_stream::ordinary_clock::Role;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_service::{DelayMechanism, PtpConfig, PtpProfile, PtpService, TestNetwork};

/// A domain of its own, never 0.
const DOMAIN: u8 = 110;

fn enabled(variable: &str) -> bool {
    let on = env_alias::var(variable).is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set {variable}=1 to run");
    }
    on
}

fn identity(last: u8) -> ClockIdentity {
    ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0x11, last])
}

fn p2p(mut config: PtpConfig, last: u8) -> PtpConfig {
    config.identity = Some(identity(last));
    config.delay_mechanism = Some(DelayMechanism::P2P);
    config
}

fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Two clocks on P2P ports in one process: the follower locks with the
/// link delay as its path delay (11.4.2 f), both measure the link and
/// answer each other (11.4.1: whether leader or follower), no Delay_Req goes,
/// and the follower gives the leader's time.
#[test]
#[ignore = "two clocks serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn two_clocks_on_p2p_ports_lock_on_loopback() {
    if !enabled("ANYWAY_STREAM_PTP_TESTS") {
        return;
    }
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 7),
        event_port: 47_419,
        general_port: 47_420,
        link: Some(LinkKind::Wired),
    };
    let start = |config| {
        PtpService::start_for_test(Ipv4Addr::LOCALHOST, config, network)
            .expect("a test clock starts on loopback")
    };
    let leader = start(p2p(PtpConfig::prefer(DOMAIN, 100), 0x10));
    let follower = start(p2p(PtpConfig::follow(DOMAIN), 0xe0));
    assert!(
        until(Duration::from_secs(20), || follower.clock().is_some()),
        "the follower locks within 20 s: {:?}",
        follower.status().peer_delay
    );
    assert_eq!(leader.status().role, Role::Leader);
    for (name, service, peer) in [("leader", &leader, 0xe0), ("follower", &follower, 0x10)] {
        let status = service.status();
        let peer_delay = status.peer_delay;
        eprintln!("{name}: {peer_delay:?}");
        assert_eq!(peer_delay.mechanism, DelayMechanism::P2P);
        assert_eq!(peer_delay.peer.map(|p| p.clock), Some(identity(peer)));
        let link = peer_delay
            .mean_link_delay_ns
            .expect("a link delay measured");
        // Loopback, software stamps: well under a millisecond.
        assert!((0..1_000_000).contains(&link), "{name}: {link} ns");
        assert!(peer_delay.responses_used >= 1, "{name}");
        assert!(peer_delay.requests_answered >= 1, "{name}");
        assert_eq!(peer_delay.multiple_responders, 0, "{name}");
        assert_eq!(status.delay_reqs_sent, 0, "{name}: no Delay_Req");
    }
    let path = follower
        .status()
        .follower
        .path_delay_ns
        .expect("a path delay");
    assert!((0..1_000_000).contains(&path), "{path}");
    // One process, one local clock: the two times compared at one instant.
    let now = local_now_ns();
    let offset = follower.clock().unwrap().ptp_ns(now) - leader.clock().unwrap().ptp_ns(now);
    eprintln!("follower - leader: {offset} ns, path delay {path} ns");
    assert!(offset.abs() < 500_000, "{offset} ns");
}

/// `ptp4l` on `lo`, peer delay, software stamps, domain 110, with these
/// extra arguments; its output is kept to show on failure. Its
/// management socket is in a directory of its own (not /var/run), which
/// `pmc` asks it through: so only ptp4l answers, not this clock too.
struct Ptp4l {
    child: Child,
    dir: std::path::PathBuf,
}

/// ptp4l's clock identity: loopback has no MAC address to make one from.
const PTP4L: &str = "020000.fffe.0022aa";

impl Ptp4l {
    fn start(name: &str, extra: &[&str]) -> Ptp4l {
        let dir = std::env::temp_dir().join(format!("anyway-ptp4l-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory for ptp4l");
        let file = std::fs::File::create(dir.join("log")).expect("a log file");
        let child = Command::new("ptp4l")
            .args(["-i", "lo", "-4", "-S", "-P", "-m"])
            .args(["--domainNumber", &DOMAIN.to_string()])
            .args(["--clockIdentity", PTP4L])
            .args(["--free_running", "1"])
            .args(["--summary_interval", "0"])
            .arg(format!("--uds_address={}", dir.join("ptp4l").display()))
            .arg(format!(
                "--uds_ro_address={}",
                dir.join("ptp4lro").display()
            ))
            .args(extra)
            .stdout(Stdio::from(file.try_clone().unwrap()))
            .stderr(Stdio::from(file))
            .spawn()
            .expect("ptp4l runs (install linuxptp)");
        Ptp4l { child, dir }
    }

    fn output(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }

    /// What `pmc` prints for a GET of `what`, asked of this ptp4l.
    fn pmc(&self, what: &str) -> String {
        let output = Command::new("pmc")
            .args(["-u", "-b", "0", "-d", &DOMAIN.to_string()])
            .arg("-s")
            .arg(self.dir.join("ptp4l"))
            .arg(format!("GET {what}"))
            .output()
            .expect("pmc runs (install linuxptp)");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

impl Drop for Ptp4l {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        eprintln!("--- ptp4l ---\n{}", self.output());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// How much later than it does every send call ends in
/// [`a_send_call_that_ends_late_does_not_shorten_the_link_ptp4l_measures`].
const LATE_NS: i64 = 200_000;

/// The defect of 2026-12-22 (CI: `ptp4l: -778 ns`): a departure was taken
/// as the middle of the send call, so a call that ended late, the packet
/// long gone, put the Pdelay_Resp's t3 after its arrival and ptp4l's link
/// delay below zero by a quarter of the lateness. With the kernel's stamps
/// it does not move; without them it does, and the status says so.
#[test]
#[ignore = "needs ptp4l, PTP's ports and a network namespace; set ANYWAY_STREAM_PTP4L_TESTS=1"]
fn a_send_call_that_ends_late_does_not_shorten_the_link_ptp4l_measures() {
    if !enabled("ANYWAY_STREAM_PTP4L_TESTS") {
        return;
    }
    let link_by_ptp4l = |withhold: bool| {
        let ptp4l = Ptp4l::start(if withhold { "late-middle" } else { "late" }, &["-s"]);
        let mut config = p2p(PtpConfig::prefer(DOMAIN, 100), 0x14);
        config.profile = PtpProfile::Ieee1588P2P;
        let ours = start_ours(config);
        ours.end_sends_late_for_test(LATE_NS);
        if withhold {
            ours.withhold_departure_stamps_for_test();
        }
        // Eight answers, so that ptp4l's own filter holds none from
        // before the hooks were set.
        assert!(
            until(Duration::from_secs(40), || {
                let p = ours.status().peer_delay;
                p.requests_answered >= 12 && p.responses_used >= 4
            }),
            "each measures the other:\n{}",
            ptp4l.output()
        );
        let text = ptp4l.pmc("PORT_DATA_SET");
        let delay: i64 = field(&text, "PORT_DATA_SET", "peerMeanPathDelay")
            .expect("ptp4l answers")
            .parse()
            .unwrap();
        let seen = (delay, ours.departure_stamps(), ours.status().peer_delay);
        // A dropped clock's threads end at their next read timeout, and
        // answer until then: a ptp4l started at once would take that for a
        // second peer and fault its port for 16 s.
        drop(ours);
        std::thread::sleep(Duration::from_secs(1));
        seen
    };
    let (delay, stamps, peer) = link_by_ptp4l(false);
    eprintln!("kernel stamps: ptp4l's {delay} ns, {stamps:?}, {peer:?}");
    assert!((0..LATE_NS / 8).contains(&delay), "ptp4l: {delay} ns");
    assert!(stamps.kernel > 0, "{stamps:?}");
    assert_eq!((stamps.middle, stamps.uncertainty_ns), (0, None));

    let (delay, stamps, peer) = link_by_ptp4l(true);
    eprintln!("middle of the call: ptp4l's {delay} ns, {stamps:?}, {peer:?}");
    // A quarter of the lateness is 50 µs.
    assert!(delay < -LATE_NS / 8, "ptp4l: {delay} ns");
    assert_eq!(stamps.kernel, 0, "{stamps:?}");
    assert!(stamps.uncertainty_ns.unwrap() >= LATE_NS / 2, "{stamps:?}");
    // This clock's own measurement is as wrong, and shown, not hidden.
    assert!(peer.last_link_delay_ns.unwrap() < 0, "{peer:?}");
    assert!(peer.negative_link_delays > 0, "{peer:?}");
    assert_eq!(peer.mean_link_delay_ns, Some(0), "{peer:?}");
}

/// The value of `field` in the block `pmc` printed for ptp4l's answer
/// to a GET of `id`.
fn field(text: &str, id: &str, field: &str) -> Option<String> {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.starts_with(PTP4L) && line.contains(&format!("RESPONSE MANAGEMENT {id}")) {
            return lines
                .by_ref()
                .take_while(|l| l.starts_with('\t') || l.starts_with(' '))
                .map(str::trim)
                .find_map(|l| l.strip_prefix(field).map(|v| v.trim().to_string()));
        }
    }
    None
}

fn start_ours(config: PtpConfig) -> PtpService {
    PtpService::start_for_test(
        Ipv4Addr::LOCALHOST,
        config,
        TestNetwork {
            group: Ipv4Addr::new(224, 0, 1, 129),
            event_port: 319,
            general_port: 320,
            link: Some(LinkKind::Wired),
        },
    )
    .expect("the clock starts on PTP's ports (run in a network namespace)")
}

/// `ptp4l -P` serving, this clock following on a P2P port: it measures
/// the link from ptp4l's answers (ptp4l answers two-step), and ptp4l from
/// this clock's (its portDS.peerMeanPathDelay, read by pmc).
#[test]
#[ignore = "needs ptp4l, PTP's ports and a network namespace; set ANYWAY_STREAM_PTP4L_TESTS=1"]
fn ptp4l_serving_and_this_clock_following_measure_each_other() {
    if !enabled("ANYWAY_STREAM_PTP4L_TESTS") {
        return;
    }
    let ptp4l = Ptp4l::start("serving", &["--priority1", "100", "--serverOnly", "1"]);
    let ours = start_ours(p2p(PtpConfig::follow(DOMAIN), 0xe1));
    let measured = until(Duration::from_secs(30), || {
        let status = ours.status();
        status.peer_delay.mean_link_delay_ns.is_some() && status.locked()
    });
    let status = ours.status();
    eprintln!("ours: {:?}", status.peer_delay);
    assert!(
        measured,
        "locked with a link delay within 30 s:\n{}",
        ptp4l.output()
    );
    let link = status.peer_delay.mean_link_delay_ns.unwrap();
    assert!((0..1_000_000).contains(&link), "{link} ns");
    assert_eq!(status.peer_delay.multiple_responders, 0);
    assert_eq!(status.delay_reqs_sent, 0);
    // ptp4l's view of the link, from this clock's answers.
    let mut text = String::new();
    let ptp4l_field = |text: &str, name| field(text, "PORT_DATA_SET", name);
    let seen = until(Duration::from_secs(10), || {
        text = ptp4l.pmc("PORT_DATA_SET");
        ptp4l_field(&text, "peerMeanPathDelay").is_some_and(|v| v != "0")
    });
    eprintln!("{text}");
    assert!(seen, "ptp4l measured the link from this clock's answers");
    let delay: i64 = ptp4l_field(&text, "peerMeanPathDelay")
        .unwrap()
        .parse()
        .unwrap();
    assert!((0..1_000_000).contains(&delay), "ptp4l: {delay} ns");
    assert_eq!(ptp4l_field(&text, "delayMechanism").as_deref(), Some("2"));
    assert!(status.peer_delay.requests_answered >= 1);
}

/// This clock serving on a P2P port, `ptp4l -P -s` following: ptp4l
/// takes it as leader (TIME_RECEIVER or UNCALIBRATED; with free_running it never
/// steps the clock to the 37 s apart the two timescales are) with a link
/// delay measured from this clock's answers; this clock measures ptp4l's.
#[test]
#[ignore = "needs ptp4l, PTP's ports and a network namespace; set ANYWAY_STREAM_PTP4L_TESTS=1"]
fn this_clock_serving_and_ptp4l_following_measure_each_other() {
    if !enabled("ANYWAY_STREAM_PTP4L_TESTS") {
        return;
    }
    let mut config = p2p(PtpConfig::prefer(DOMAIN, 100), 0x12);
    config.profile = PtpProfile::Ieee1588P2P;
    let ours = start_ours(config);
    assert!(
        until(Duration::from_secs(15), || ours.status().role
            == Role::Leader),
        "serves within 15 s"
    );
    let ptp4l = Ptp4l::start("following", &["-s"]);
    let mut text = String::new();
    const OURS: &str = "020000.fffe.001112";
    let following = until(Duration::from_secs(30), || {
        text = ptp4l.pmc("PORT_DATA_SET");
        let state = field(&text, "PORT_DATA_SET", "portState");
        matches!(state.as_deref(), Some("SLAVE" | "UNCALIBRATED"))
            && field(&text, "PORT_DATA_SET", "peerMeanPathDelay").is_some_and(|v| v != "0")
    });
    eprintln!("{text}");
    assert!(
        following,
        "ptp4l follows with a link delay:\n{}",
        ptp4l.output()
    );
    let parent = ptp4l.pmc("PARENT_DATA_SET");
    eprintln!("{parent}");
    assert_eq!(
        field(&parent, "PARENT_DATA_SET", "grandmasterIdentity").as_deref(),
        Some(OURS)
    );
    let measured = until(Duration::from_secs(10), || {
        ours.status().peer_delay.mean_link_delay_ns.is_some()
    });
    let status = ours.status();
    eprintln!("ours: {:?}", status.peer_delay);
    assert!(measured, "this clock measured ptp4l's answers");
    let delay: i64 = field(&text, "PORT_DATA_SET", "peerMeanPathDelay")
        .unwrap()
        .parse()
        .unwrap();
    assert!((0..1_000_000).contains(&delay), "ptp4l: {delay} ns");
    let stamps = ours.departure_stamps();
    eprintln!("{stamps:?}");
    assert_eq!((stamps.card, stamps.middle), (0, 0), "{stamps:?}");
    assert!(status.peer_delay.requests_answered >= 1);
}
