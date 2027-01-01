// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway doctor`: checks this computer and the network it is on for the
//! usual audio-over-IP problems, and prints a plain report (or JSON).
//!
//! Every check is bounded in time and reads only. What goes on the
//! network: one join of a test group and a few small packets to it (see
//! [`loopback`]), and, as `anyway discover` does, multicast DNS queries
//! for RAVENNA sessions and an RTSP DESCRIBE to each device that lists
//! one. Otherwise it listens: PTP, SAP and IGMP. It sends no PTP and sets
//! nothing, unless `--stamp-test` asks for the test of the card's stamps
//! ([`stamps`]).

pub(crate) mod host;
mod igmp;
mod link;
mod loopback;
mod ptp;
pub(crate) mod report;
mod sessions;
mod sockets;
mod stamps;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_stream::browse::{Browser, Lookup, StreamEvent, Via};
use anyway_stream::net;
use anyway_stream::proto::sdp::RefClock;
use anyway_stream::ptp_condition::{EthernetListener, EthernetLook};
use anyway_stream::timestamping::check;

use report::{Check, RunFacts, Status};

/// How long the checks listen by default.
pub(crate) const DEFAULT_SECONDS: u64 = 5;
/// How long `--long` listens: past one default IGMP query interval
/// (125 s), and four SAP announcement periods.
pub(crate) const LONG_SECONDS: u64 = 130;
const _: () = assert!(LONG_SECONDS > igmp::QUERY_INTERVAL_S);

/// What the run is asked to do.
pub(crate) struct Options<'a> {
    pub(crate) interface: Ipv4Addr,
    pub(crate) domain: u8,
    pub(crate) seconds: u64,
    pub(crate) json: bool,
    /// `--stamp-test`: send PTP on a free domain and time the card's stamps.
    pub(crate) stamp_test: bool,
    pub(crate) lookup: &'a Lookup,
}

/// How long to listen, from `--seconds` and `--long`.
pub(crate) fn listen_seconds(seconds: Option<u64>, long: bool) -> u64 {
    seconds.unwrap_or(if long { LONG_SECONDS } else { DEFAULT_SECONDS })
}

/// The stamp test's domain is free only if nobody was heard on it for a
/// while.
fn seconds_for(seconds: u64, stamp_test: bool) -> u64 {
    if stamp_test {
        seconds.max(stamps::LISTEN_AT_LEAST)
    } else {
        seconds
    }
}

/// This machine's clock now, as TAI nanoseconds (UTC plus TAI − UTC as
/// this machine knows it, `net::tai_offset`).
fn tai_now_ns() -> i64 {
    net::system_tai_ns()
}

/// A number for this run, to tell its own test packets from another's.
fn run_number() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    now ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15
}

fn stop_at(start: Instant, seconds: u64) -> impl Fn() -> bool {
    let end = start + Duration::from_secs(seconds);
    move || Instant::now() >= end || crate::stopped()
}

type PtpResult = Result<(ptp::Heard, bool), ptp::NotHeard>;

fn listen_ptp(interface: Ipv4Addr, start: Instant, seconds: u64) -> PtpResult {
    let open = |port| {
        net::open_receiver(anyway_stream::proto::ptp::MULTICAST, port, interface, true).map_err(
            |e| match e.kind() {
                std::io::ErrorKind::PermissionDenied => ptp::NotHeard::Permission(e.to_string()),
                std::io::ErrorKind::AddrInUse => ptp::NotHeard::Held(e.to_string()),
                _ => ptp::NotHeard::Other(e.to_string()),
            },
        )
    };
    let general = open(anyway_stream::proto::ptp::GENERAL_PORT)?;
    let event = open(anyway_stream::proto::ptp::EVENT_PORT)?;
    let _known = check::announce_listener(&event);
    let readable = sockets::enable_tos(&event) & sockets::enable_tos(&general);
    for socket in [&general, &event] {
        let _ = socket.set_read_timeout(Some(Duration::from_millis(20)));
    }
    let done = stop_at(start, seconds);
    let mut heard = ptp::Heard::default();
    // PTP that is not over IP, which these sockets do not hear.
    let mut ethernet = EthernetListener::open(interface);
    heard.ethernet_look = match &ethernet {
        Ok(_) => EthernetLook::Looked,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => EthernetLook::NotPermitted,
        Err(_) => EthernetLook::NotLooked,
    };
    let mut buf = [0u8; 1500];
    while !done() {
        if let Ok(ethernet) = &mut ethernet {
            heard.ethernet = ethernet.look(net::local_now_ns());
        }
        for socket in [&event, &general] {
            match sockets::recv(socket, &mut buf) {
                Ok((n, Some(from), dscp)) => {
                    let run_ns = start.elapsed().as_nanos() as i64;
                    heard.record(from, &buf[..n], tai_now_ns(), run_ns, dscp);
                }
                Ok(_) => {}
                Err(e) if net::is_timeout(&e) || net::is_interrupted(&e) => {}
                // One datagram's error (Windows: one longer than the buffer).
                Err(_) => {}
            }
        }
    }
    Ok((heard, readable))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn listen_igmp(name: &str, start: Instant, seconds: u64) -> igmp::Listened {
    use std::io::Read;
    let socket = match sockets::igmp_socket(name) {
        Ok(socket) => socket,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return igmp::Listened::NoPermission
        }
        Err(e) => {
            return igmp::Listened::Failed(format!(
                "could not listen on {name} alone ({e}); a query from another interface would \
                 have counted"
            ))
        }
    };
    let done = stop_at(start, seconds);
    let mut queries = Vec::new();
    let mut buf = [0u8; 1500];
    while !done() {
        match (&socket).read(&mut buf) {
            Ok(n) => {
                if let Some(q) = igmp::query(&buf[..n]) {
                    if queries.len() < 256 {
                        queries.push(q);
                    }
                }
            }
            Err(e) if net::is_timeout(&e) || net::is_interrupted(&e) => {}
            Err(e) => return igmp::Listened::Failed(e.to_string()),
        }
    }
    igmp::Listened::Heard(queries)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn listen_igmp(_name: &str, _start: Instant, _seconds: u64) -> igmp::Listened {
    igmp::Listened::NotHere
}

fn multicast_test(interface: Ipv4Addr, start: Instant, seconds: u64) -> loopback::Outcome {
    let mut outcome = loopback::Outcome::default();
    let receiver = match net::open_receiver(loopback::GROUP, loopback::PORT, interface, true) {
        Ok(socket) => socket,
        Err(e) => {
            outcome.join_error = Some(e.to_string());
            return outcome;
        }
    };
    sockets::enable_tos(&receiver);
    let _ = receiver.set_read_timeout(Some(Duration::from_millis(50)));
    let sender = match net::open_sender_reporting(interface, 1, loopback::DSCP) {
        Ok((socket, warning)) => {
            outcome.mark_warning = warning;
            socket
        }
        Err(e) => {
            outcome.send_error = Some(e.to_string());
            return outcome;
        }
    };
    let run = run_number();
    let done = stop_at(start, seconds);
    let to = std::net::SocketAddrV4::new(loopback::GROUP, loopback::PORT);
    let mut next_send = Instant::now();
    let mut buf = [0u8; 256];
    while !done() {
        if Instant::now() >= next_send {
            let data = loopback::payload(run, outcome.sent, std::env::consts::OS);
            match sender.send_to(&data, to) {
                Ok(_) => outcome.sent += 1,
                Err(e) => {
                    outcome.send_error = Some(e.to_string());
                    return outcome;
                }
            }
            next_send += Duration::from_secs(1);
        }
        match sockets::recv(&receiver, &mut buf) {
            Ok((n, from, dscp)) => outcome.record(run, from, &buf[..n], dscp),
            Err(e) if net::is_timeout(&e) || net::is_interrupted(&e) => {}
            Err(_) => {}
        }
    }
    // The last packet's echo, if it is on its way.
    let _ = receiver.set_read_timeout(Some(Duration::from_millis(100)));
    if let Ok((n, from, dscp)) = sockets::recv(&receiver, &mut buf) {
        outcome.record(run, from, &buf[..n], dscp);
    }
    outcome
}

struct SessionsHeard {
    seen: Vec<sessions::Seen>,
    left_out: Vec<String>,
    ravenna_unavailable: Option<String>,
    error: Option<String>,
}

fn listen_sessions(
    interface: Ipv4Addr,
    lookup: &Lookup,
    start: Instant,
    seconds: u64,
) -> SessionsHeard {
    let mut heard = SessionsHeard {
        seen: Vec::new(),
        left_out: Vec::new(),
        ravenna_unavailable: None,
        error: None,
    };
    let mut browser = match Browser::start(interface, lookup) {
        Ok(browser) => browser,
        Err(e) => {
            heard.error = Some(e.to_string());
            return heard;
        }
    };
    let done = stop_at(start, seconds);
    let mut events = Vec::new();
    while !done() {
        if let Err(e) = browser.poll(&mut events) {
            heard.error = Some(e.to_string());
            break;
        }
        for event in events.drain(..) {
            match event {
                StreamEvent::Found {
                    stream,
                    from,
                    via,
                    key,
                    ..
                } => {
                    let via = match via {
                        Via::Sap => "sap",
                        _ => "ravenna",
                    };
                    let key = key.to_string();
                    // A new version of a session replaces the old.
                    heard.seen.retain(|s| {
                        s.key != key
                            || s.stream.destination != stream.destination
                            || s.stream.port != stream.port
                    });
                    if heard.seen.len() < 512 {
                        heard.seen.push(sessions::Seen {
                            stream,
                            from,
                            via,
                            key,
                        });
                    }
                }
                StreamEvent::LeftOut { left_out, from, .. } if heard.left_out.len() < 64 => {
                    heard.left_out.push(format!("{left_out}  from {from}"));
                }
                _ => {}
            }
        }
    }
    heard.ravenna_unavailable = browser.ravenna_unavailable().map(str::to_string);
    heard
}

/// What is read of this machine, while the listening goes on.
struct HostFacts {
    link: Vec<Check>,
    permissions: Option<Check>,
    realtime: Check,
    firewall: Check,
    synchronised: Option<bool>,
    time_programs: Vec<String>,
}

/// What one system shows of the interface and the firewall.
struct SystemFacts {
    link: link::Facts,
    eee_fix: Option<String>,
    firewall: Check,
    permissions: Option<Check>,
    time_programs: Vec<String>,
}

impl SystemFacts {
    fn unread() -> SystemFacts {
        SystemFacts {
            link: link::Facts::default(),
            eee_fix: None,
            firewall: Check::new(
                "firewall",
                Status::Skip,
                "not checked: the firewall's settings are not read on this system",
            ),
            permissions: None,
            time_programs: Vec::new(),
        }
    }
}

/// How long one program asked about this machine may take.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ASK_LIMIT: Duration = Duration::from_secs(3);

fn wired(interface: Ipv4Addr) -> Option<bool> {
    match net::link_kind(interface) {
        net::LinkKind::Wired => Some(true),
        net::LinkKind::Wireless => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn system_facts(name: &str, interface: Ipv4Addr) -> SystemFacts {
    let mut out = SystemFacts::unread();
    let facts = &mut out.link;
    facts.wired = wired(interface);
    let sys = |file: &str| std::fs::read_to_string(format!("/sys/class/net/{name}/{file}")).ok();
    facts.speed_mbps = sys("speed")
        .and_then(|t| t.trim().parse::<i64>().ok())
        .filter(|s| *s > 0)
        .map(|s| s as u64);
    facts.full_duplex = sys("duplex").and_then(|t| match t.trim() {
        "full" => Some(true),
        "half" => Some(false),
        _ => None,
    });
    facts.mtu = sys("mtu").and_then(|t| t.trim().parse().ok());
    if facts.wired == Some(true) {
        match ["ethtool", "/usr/sbin/ethtool", "/sbin/ethtool"]
            .iter()
            .find_map(|program| host::run_bounded(program, &["--show-eee", name], ASK_LIMIT))
        {
            Some((_, text)) => {
                facts.eee = link::ethtool_eee(&text);
                if facts.eee.is_none() {
                    facts.eee_unread = Some(format!(
                        "`ethtool --show-eee {name}` does not say for this interface"
                    ));
                }
            }
            None => facts.eee_unread = Some("`ethtool` is not installed".into()),
        }
        out.eee_fix = Some(format!(
            "sudo ethtool --set-eee {name} eee off (until the next restart), and turn it off \
             on the switch port"
        ));
    } else {
        facts.eee_unread = Some("Energy-Efficient Ethernet is read on a wired port only".into());
    }
    out.permissions = Some(host::linux_permissions_check(
        &host::linux_permissions(),
        &this_program(),
    ));
    out.time_programs = host::running_time_programs();
    out.firewall = linux_firewall(name);
    out
}

#[cfg(target_os = "macos")]
fn system_facts(name: &str, interface: Ipv4Addr) -> SystemFacts {
    let mut out = SystemFacts::unread();
    let facts = &mut out.link;
    facts.wired = wired(interface);
    if let Some((_, text)) = host::run_bounded("/sbin/ifconfig", &[name], ASK_LIMIT) {
        let read = link::mac_ifconfig(&text);
        facts.speed_mbps = read.speed_mbps;
        facts.full_duplex = read.full_duplex;
        facts.mtu = read.mtu;
        facts.eee = read.eee.filter(|_| facts.wired == Some(true));
    }
    if facts.eee.is_none() {
        facts.eee_unread = Some("`ifconfig` shows it only for a wired port that offers it".into());
    }
    out.eee_fix = Some("macOS has no setting for it: turn it off on the switch port".into());
    let fw = "/usr/libexec/ApplicationFirewall/socketfilterfw";
    if let (Some((_, global)), Some((_, block))) = (
        host::run_bounded(fw, &["--getglobalstate"], ASK_LIMIT),
        host::run_bounded(fw, &["--getblockall"], ASK_LIMIT),
    ) {
        out.firewall = host::mac_firewall_check(&global, &block);
    }
    out
}

#[cfg(windows)]
fn system_facts(name: &str, interface: Ipv4Addr) -> SystemFacts {
    let _ = name;
    let mut out = SystemFacts::unread();
    let program = this_program();
    let script = link::windows_script(interface, &program);
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let powershell = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
    match host::run_bounded(
        &powershell,
        &["-NoProfile", "-NonInteractive", "-Command", &script],
        Duration::from_secs(8),
    ) {
        Some((_, text)) => {
            out.link = link::windows_facts(&text);
            if out.link.eee.is_none() {
                out.link.eee_unread =
                    Some("the adapter's driver shows no Energy-Efficient Ethernet setting".into());
            }
            out.eee_fix = Some(
                "Device Manager, the adapter, Advanced: set Energy-Efficient Ethernet (or Green \
                 Ethernet) to Disabled, and turn it off on the switch port"
                    .into(),
            );
            out.firewall = host::windows_firewall_check(
                &link::windows_firewall(&text),
                &link::windows_rules(&text),
                link::windows_category(&text).as_deref(),
                &program,
            );
        }
        None => out.link.eee_unread = Some("PowerShell did not answer in time".into()),
    }
    if out.link.wired.is_none() {
        out.link.wired = wired(interface);
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn system_facts(_name: &str, _interface: Ipv4Addr) -> SystemFacts {
    SystemFacts::unread()
}

fn host_facts(name: &str, interface: Ipv4Addr) -> HostFacts {
    let system = system_facts(name, interface);
    HostFacts {
        link: link::checks(name, &system.link, system.eee_fix),
        permissions: system.permissions,
        realtime: host::realtime_check(host::realtime_granted(), std::env::consts::OS),
        firewall: system.firewall,
        synchronised: host::clock_synchronised(),
        time_programs: system.time_programs,
    }
}

#[cfg(target_os = "linux")]
fn linux_firewall(name: &str) -> Check {
    let Some((state, _)) = host::run_bounded("firewall-cmd", &["--state"], ASK_LIMIT) else {
        return Check::new(
            "firewall",
            Status::Skip,
            "not checked: firewalld is not installed, and other firewalls (ufw, nftables) need root to read",
        )
        .detail("let in UDP 319, 320, 5004, 9875 and 5353, and IGMP; see TROUBLESHOOTING.md, \"Nothing is found\"");
    };
    if state != 0 {
        return Check::new("firewall", Status::Ok, "firewalld is not running");
    }
    let zone = host::run_bounded(
        "firewall-cmd",
        &[&format!("--get-zone-of-interface={name}")],
        ASK_LIMIT,
    )
    .filter(|(code, _)| *code == 0)
    .map(|(_, z)| z.trim().to_string());
    let args: Vec<String> = match &zone {
        Some(zone) => vec![format!("--zone={zone}"), "--list-all".into()],
        None => vec!["--list-all".into()],
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match host::run_bounded("firewall-cmd", &args, ASK_LIMIT) {
        Some((0, text)) => host::firewalld_check(&host::firewalld_zone(&text)),
        _ => Check::new(
            "firewall",
            Status::Skip,
            "not checked: firewalld runs but would not show its settings to this user",
        ),
    }
}

/// This program's path, for the commands that give it rights.
fn this_program() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<path to anyway>".into())
}

/// Whether this program may set a card's stamps (Linux's `cap_net_admin`).
fn may_set_the_card() -> bool {
    #[cfg(target_os = "linux")]
    {
        host::linux_permissions()
            .caps
            .is_some_and(|caps| host::has_cap(caps, host::CAP_NET_ADMIN))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The PTP domains that the stamp test keeps off: every one heard, those
/// that streams name as their clock's, and `asked` (`--domain`).
fn domains_in_use(
    heard: &ptp::Heard,
    sessions: &[sessions::Seen],
    asked: u8,
) -> std::collections::BTreeSet<u8> {
    let mut in_use = heard.domains();
    in_use.insert(asked);
    in_use.extend(sessions.iter().filter_map(|s| match s.stream.ref_clock {
        RefClock::Ptp { domain, .. } => Some(domain),
        _ => None,
    }));
    in_use
}

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Runs the checks and prints the report. Returns the exit status.
pub(crate) fn run(options: Options<'_>) -> i32 {
    let Options {
        interface,
        domain,
        seconds,
        json,
        stamp_test,
        lookup,
    } = options;
    let seconds = seconds_for(seconds, stamp_test);
    let name = net::interfaces()
        .into_iter()
        .find(|(_, a)| *a == interface)
        .map(|(n, _)| n)
        .unwrap_or_else(|| interface.to_string());
    eprintln!(
        "Checking this computer and its network for {seconds} s. Sent: a join of the test group \
         {} and a small test packet to it each second; joins of the PTP, SAP and multicast DNS \
         groups to listen; multicast DNS queries for RAVENNA sessions, as `discover` asks, and a \
         description from each device that lists one. {}{}",
        loopback::GROUP,
        if stamp_test {
            "The stamp test comes last: if this system and the card allow it, it sends PTP and \
             sets the card, and says exactly what before it does. Until then no PTP is sent and \
             no setting is changed."
        } else {
            "No PTP is sent and no setting is changed."
        },
        if cfg!(windows) {
            " Windows may ask once whether to let this program receive."
        } else {
            ""
        }
    );
    // The card before any socket of this run could be taken for a PTP program.
    let card = check::inspect(interface);
    // Listened to when it stamps already: which versions come stamped.
    let set_on = card
        .as_ref()
        .ok()
        .filter(|card| card.stamps_received())
        .and_then(|card| card.set_on());
    // The ports first, before this run's own listeners hold them.
    let port_states: Vec<(u16, &str, host::PortState)> = host::PORTS
        .iter()
        .map(|(port, what)| (*port, *what, host::probe_port(*port)))
        .collect();
    let start = Instant::now();
    let (ptp_heard, igmp_heard, loop_outcome, sessions_heard, host, arrivals) =
        std::thread::scope(|scope| {
            let ptp = scope.spawn(|| listen_ptp(interface, start, seconds));
            let igmp = scope.spawn(|| listen_igmp(&name, start, seconds));
            let mcast = scope.spawn(|| multicast_test(interface, start, seconds));
            let sessions = scope.spawn(|| listen_sessions(interface, lookup, start, seconds));
            let host = scope.spawn(|| host_facts(&name, interface));
            let arrivals = set_on.map(|set| {
                scope.spawn(move || {
                    check::listen(interface, set.rx_filter, &stop_at(start, seconds))
                })
            });
            (
                ptp.join()
                    .unwrap_or_else(|_| Err(ptp::NotHeard::Other("the listener stopped".into()))),
                igmp.join()
                    .unwrap_or_else(|_| igmp::Listened::Failed("the listener stopped".into())),
                mcast.join().unwrap_or_default(),
                sessions.join().unwrap_or(SessionsHeard {
                    seen: Vec::new(),
                    left_out: Vec::new(),
                    ravenna_unavailable: None,
                    error: Some("the listener stopped".into()),
                }),
                host.join().ok(),
                arrivals
                    .and_then(|thread| thread.join().ok()?.ok())
                    .unwrap_or_default(),
            )
        });
    let listened = start.elapsed().as_secs().min(seconds).max(1);
    let may_set = may_set_the_card();
    let live = if stamp_test {
        let in_use = match &ptp_heard {
            Ok((heard, _)) => Ok(domains_in_use(heard, &sessions_heard.seen, domain)),
            Err(
                ptp::NotHeard::Permission(e) | ptp::NotHeard::Held(e) | ptp::NotHeard::Other(e),
            ) => Err(e.clone()),
        };
        stamps::run(interface, may_set, in_use)
    } else {
        stamps::Live::NotAsked
    };

    let mut checks: Vec<Check> = Vec::new();
    if let Some(host) = &host {
        checks.extend(host.link.iter().cloned());
    }
    checks.push(loopback::check(&loop_outcome, &name));
    checks.push(igmp::check(&igmp_heard, listened));
    let ptp_view = ptp_heard.as_ref().map(|(heard, _)| heard);
    let dscp_readable = ptp_heard.as_ref().map(|(_, r)| *r).unwrap_or(false);
    let mut ptp_checks = ptp::checks(ptp_view, domain, listened, dscp_readable);
    if let Some(peers) = loopback::dscp_from_peers(&loop_outcome) {
        let from_ptp = ptp_checks.pop().map(|c| format!("from PTP: {}", c.summary));
        let mut peers = peers;
        peers.details.extend(from_ptp);
        ptp_checks.push(peers);
    } else if let Some(warning) = &loop_outcome.mark_warning {
        if let Some(last) = ptp_checks.last_mut() {
            last.details.push(warning.clone());
        }
    }
    checks.extend(ptp_checks);
    let around = stamps::Around {
        name: &name,
        link: net::link_kind(interface),
        os: std::env::consts::OS,
        may_set,
        setcap: host::setcap_line(
            "cap_net_admin,cap_net_bind_service,cap_sys_nice",
            &this_program(),
        ),
    };
    let card = card
        .as_ref()
        .map_err(|e| std::io::Error::new(e.kind(), e.to_string()));
    checks.push(stamps::check(&around, card, arrivals, &live));

    // Time.
    let (synchronised, programs) = host
        .as_ref()
        .map(|h| (h.synchronised, h.time_programs.clone()))
        .unwrap_or((None, Vec::new()));
    let (mut status, summary, mut fix) = host::time_service_words(synchronised, &programs);
    let (ptp_status, lines, ptp_fix) = ptp::time_lines(ptp_view.ok(), domain, synchronised);
    if ptp_status > status {
        status = ptp_status;
        fix = ptp_fix.or(fix);
    }
    let mut time = Check::new("time", status, summary).details(lines);
    time.fix = fix;
    checks.push(time);

    // Sessions.
    let leaders: BTreeMap<u8, anyway_stream::proto::ptp::ClockIdentity> = match ptp_view {
        Ok(heard) => heard
            .clocks
            .keys()
            .map(|(d, _)| *d)
            .collect::<std::collections::BTreeSet<u8>>()
            .into_iter()
            .filter_map(|d| heard.leader(d).map(|(_, a)| (d, a.grandmaster)))
            .collect(),
        Err(_) => BTreeMap::new(),
    };
    checks.push(match &sessions_heard.error {
        Some(error) => Check::new(
            "sessions",
            Status::Skip,
            format!("not checked: could not listen for sessions ({error})"),
        ),
        None => sessions::check(
            &sessions_heard.seen,
            &sessions_heard.left_out,
            &leaders,
            listened,
            sessions_heard.ravenna_unavailable.as_deref(),
        ),
    });

    // This machine.
    checks.push(host::ports_check(&port_states));
    // What opens a firewall found shut on Windows.
    let mut shut: Option<String> = None;
    if let Some(host) = &host {
        let mut firewall = host.firewall.clone();
        // Evidence that the firewall lets something in: it was heard.
        let heard_any = ptp_view.map(|h| !h.clocks.is_empty()).unwrap_or(false)
            || !sessions_heard.seen.is_empty()
            || !loop_outcome.peers.is_empty();
        let shut_here = cfg!(windows) && firewall.status == Status::Fail;
        if heard_any {
            firewall.details.push(if shut_here {
                "something was heard all the same: another rule lets that much in (often \
                 multicast DNS, for every program)"
                    .into()
            } else {
                "PTP, sessions or another machine's test were heard here, so that much gets in"
                    .into()
            });
        }
        // A rule this program did not read (a domain's policy) may do so.
        let ptp_heard = ptp_view.is_ok_and(|h| !h.clocks.is_empty());
        if shut_here && ptp_heard {
            firewall.status = Status::Warn;
        }
        shut = (cfg!(windows) && firewall.status == Status::Fail)
            .then(|| firewall.fix.clone())
            .flatten();
        checks.push(firewall);
        checks.extend(host.permissions.clone());
        checks.push(host.realtime.clone());
    }

    // Nothing else can be judged behind a shut firewall.
    if let (Some(open), Some(ptp)) = (&shut, checks.iter_mut().find(|c| c.id == "ptp")) {
        if ptp.status != Status::Ok {
            ptp.fix = Some(format!("first the Windows firewall (see above): {open}"));
        }
    }

    let facts = RunFacts {
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        interface_name: name,
        interface_address: interface.to_string(),
        domain,
        seconds: listened,
        root: running_as_root(),
    };
    let mut checks = report::complete(checks, |id| match id {
        "permissions" => {
            "not needed on this system: only Linux asks for a permission for PTP's ports"
                .to_string()
        }
        _ => "not checked: this part of the run did not come back".to_string(),
    });
    // Shut, it is the first thing to read.
    if let (Some(_), Some(at)) = (&shut, checks.iter().position(|c| c.id == "firewall")) {
        checks[..=at].rotate_right(1);
    }
    let text = if json {
        report::json(&facts, &checks)
    } else {
        report::text(&facts, &checks)
    };
    // A closed standard output (a pipe into `head`) is not an error here.
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
    report::exit_status(&checks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listen_is_a_few_seconds_unless_asked() {
        assert_eq!(listen_seconds(None, false), DEFAULT_SECONDS);
        assert_eq!(listen_seconds(None, true), LONG_SECONDS);
        assert_eq!(listen_seconds(Some(20), false), 20);
    }

    fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
        <crate::Cli as clap::Parser>::try_parse_from(args)
    }

    #[test]
    fn the_stamp_test_listens_5_s_at_least() {
        assert_eq!(seconds_for(1, true), 5);
        assert_eq!(seconds_for(130, true), 130);
        assert_eq!(seconds_for(1, false), 1);
    }

    #[test]
    fn the_stamp_test_keeps_off_every_domain_heard_named_or_asked_for() {
        use anyway_stream::proto::ptp::{self as wire, ClockIdentity, PortIdentity};
        let mut heard = ptp::Heard::default();
        // A follower alone uses its domain too.
        let header = wire::Header {
            message_type: wire::DELAY_REQ,
            domain: 100,
            flags: 0,
            correction: 0,
            source: PortIdentity {
                clock: ClockIdentity([1; 8]),
                port: 1,
            },
            sequence_id: 1,
            log_interval: 0x7f,
        };
        let bytes = wire::write(&header, &wire::Message::DelayReq { origin_ns: 0 }).unwrap();
        heard.record(Ipv4Addr::new(192, 0, 2, 7), &bytes, 0, 0, None);
        let sdp = "v=0\r\no=- 1 1 IN IP4 192.0.2.7\r\ns=x\r\nc=IN IP4 239.69.0.1/32\r\nt=0 0\r\n\
                   m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
                   a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-00-00-01:101\r\n\
                   a=mediaclk:direct=0\r\n";
        let stream = anyway_stream::proto::sdp::Sdp::parse(sdp)
            .unwrap()
            .streams()
            .remove(0);
        let seen = sessions::Seen {
            stream,
            from: Ipv4Addr::new(192, 0, 2, 7).into(),
            via: "sap",
            key: "k".into(),
        };
        let in_use = domains_in_use(&heard, &[seen], 102);
        assert_eq!(in_use.iter().copied().collect::<Vec<_>>(), [100, 101, 102]);
        assert_eq!(stamps::free_domain(&in_use), Some(103));
    }

    #[test]
    fn the_flags_are_bounded() {
        let crate::Command::Doctor {
            seconds,
            long,
            json,
            stamp_test,
        } = parse(&["anyway", "doctor", "--seconds", "600", "--json"])
            .unwrap()
            .command
        else {
            panic!("not doctor");
        };
        assert_eq!((seconds, long, json), (Some(600), false, true));
        // PTP is sent only when asked for by its own flag.
        assert!(!stamp_test);
        assert!(parse(&["anyway", "doctor", "--stamp-test"]).is_ok());
        assert!(parse(&["anyway", "doctor", "--seconds", "0"]).is_err());
        assert!(parse(&["anyway", "doctor", "--seconds", "601"]).is_err());
        let both = parse(&["anyway", "doctor", "--seconds", "9", "--long"]);
        assert_eq!(
            both.err().map(|e| e.kind()),
            Some(clap::error::ErrorKind::ArgumentConflict)
        );
    }
}
