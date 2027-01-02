// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! This machine: the permission for PTP's ports (Linux's setcap step),
//! real-time scheduling, the time service, the firewall's settings as far
//! as they can be read without root, and the ports Anyway uses. Every
//! check here reads; none changes a setting.

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyway_stream::net;

use super::link::{WindowsProfile, WindowsRule};
use super::report::{Check, Status};

/// Runs a program with no input and returns its exit code and standard
/// output, or `None` when it cannot be started or does not finish within
/// `limit` (it is then killed). Standard error is dropped.
pub(crate) fn run_bounded(program: &str, args: &[&str], limit: Duration) -> Option<(i32, String)> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (send, received) = std::sync::mpsc::channel();
    // Not joined: a grandchild that keeps the pipe open would hold it.
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        let _ = send.send(text);
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    // The output once the program has ended; a grandchild still holding
    // the pipe is not waited for past the limit.
    let left = limit
        .saturating_sub(start.elapsed())
        .max(Duration::from_millis(100));
    let text = received.recv_timeout(left).unwrap_or_default();
    Some((
        status.code().unwrap_or(-1),
        String::from_utf8_lossy(&text).into_owned(),
    ))
}

// ---------------------------------------------------------------- Linux

/// Linux capability numbers (linux/capability.h).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const CAP_NET_BIND_SERVICE: u32 = 10;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const CAP_SYS_NICE: u32 = 23;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const CAP_NET_ADMIN: u32 = 12;

/// The effective capabilities from `/proc/self/status`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn effective_caps(status: &str) -> Option<u64> {
    let hex = status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))?
        .trim();
    u64::from_str_radix(hex, 16).ok()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn has_cap(caps: u64, cap: u32) -> bool {
    caps & (1 << cap) != 0
}

/// What Linux says of this process's permissions.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LinuxPermissions {
    pub(crate) caps: Option<u64>,
    /// `net.ipv4.ip_unprivileged_port_start`.
    pub(crate) unprivileged_port_start: Option<u32>,
    pub(crate) root: bool,
}

/// The command that gives the program `exe` the capabilities `caps`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn setcap_line(caps: &str, exe: &str) -> String {
    let quoted = if exe.contains([' ', '\'', '"', '$', '\\']) {
        format!("'{}'", exe.replace('\'', "'\\''"))
    } else {
        exe.to_string()
    };
    format!("sudo setcap {caps}+ep {quoted}")
}

/// The `permissions` check on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn linux_permissions_check(p: &LinuxPermissions, exe: &str) -> Check {
    let setcap = setcap_line("cap_net_bind_service,cap_sys_nice", exe);
    if p.root {
        return Check::new(
            "permissions",
            Status::Skip,
            "not checked: running as root, which has every permission; run once without sudo \
             to check the setcap step",
        )
        .detail(format!("the step is: {setcap}"));
    }
    if let Some(start) = p.unprivileged_port_start {
        if start <= 319 {
            return Check::new(
                "permissions",
                Status::Ok,
                format!(
                    "ports from {start} up need no permission on this system \
                     (net.ipv4.ip_unprivileged_port_start), so PTP's 319 and 320 are open to it"
                ),
            );
        }
    }
    match p.caps {
        Some(caps) if has_cap(caps, CAP_NET_BIND_SERVICE) => {
            let mut check = Check::new(
                "permissions",
                Status::Ok,
                "this program may use PTP's ports 319 and 320 (cap_net_bind_service)",
            );
            if !has_cap(caps, CAP_SYS_NICE) {
                check = check.detail("cap_sys_nice is not given: see the `realtime` check");
            }
            check
        }
        Some(_) => Check::new(
            "permissions",
            Status::Fail,
            "this program may not use PTP's ports 319 and 320: following or serving PTP will fail",
        )
        .detail("a rebuild or reinstall removes the permission; give it again after each")
        .fix(setcap),
        None => Check::new(
            "permissions",
            Status::Skip,
            "not checked: /proc/self/status gives no capabilities",
        ),
    }
}

/// Reads this process's Linux permissions.
#[cfg(target_os = "linux")]
pub(crate) fn linux_permissions() -> LinuxPermissions {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let start = std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start")
        .ok()
        .and_then(|t| t.trim().parse().ok());
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    LinuxPermissions {
        caps: effective_caps(&status),
        unprivileged_port_start: start,
        root,
    }
}

/// The programs keeping time on Linux, found by name in `/proc`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const TIME_PROGRAMS: [&str; 7] = [
    "chronyd",
    "ntpd",
    "systemd-timesyn",
    "ptp4l",
    "phc2sys",
    "timemaster",
    "openntpd",
];

#[cfg(target_os = "linux")]
pub(crate) fn running_time_programs() -> Vec<String> {
    let mut found = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
            let comm = comm.trim();
            if TIME_PROGRAMS.contains(&comm) && !found.iter().any(|f| f == comm) {
                found.push(comm.to_string());
            }
        }
    }
    found.sort();
    found
}

// ------------------------------------------------------------ real time

/// The `realtime` check: a short-lived thread asks for real-time
/// scheduling as the sending thread does, and is ended.
pub(crate) fn realtime_check(granted: bool, os: &str) -> Check {
    if granted {
        return Check::new(
            "realtime",
            Status::Ok,
            "real-time scheduling is granted to this program's timing threads",
        );
    }
    let fix = match os {
        "linux" => "give the program cap_sys_nice with the setcap line of the `permissions` check (both at once: a second setcap replaces the first); a real-time limit for the user (`rtprio` in /etc/security/limits.d, as audio groups often have) also grants it",
        "windows" => "the Multimedia Class Scheduler service (MMCSS) refused: check that the service is running",
        _ => "nothing known to fix on this system",
    };
    Check::new(
        "realtime",
        Status::Warn,
        "real-time scheduling was refused: packet timing will be looser on a busy machine",
    )
    .fix(fix)
}

pub(crate) fn realtime_granted() -> bool {
    std::thread::spawn(|| anyway_stream::realtime::promote_current_thread(1_000_000, 200_000))
        .join()
        .unwrap_or(false)
}

// ----------------------------------------------------------------- time

/// Whether the kernel says the system clock is kept by a time service
/// (`ntp_adjtime`, which asks for no change). `None` where it does not
/// say.
pub(crate) fn clock_synchronised() -> Option<bool> {
    // macOS: whether its time service clears the kernel's unsynchronised
    // flag is not verified, so it is not asked (the check is SKIP there).
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: an all-zero timex asks for no change (modes 0); the call
        // only fills it in.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        let state = unsafe { libc::ntp_adjtime(&mut timex) };
        if state < 0 {
            return None;
        }
        Some(state != libc::TIME_ERROR && timex.status & libc::STA_UNSYNC == 0)
    }
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let w32tm = format!(r"{root}\System32\w32tm.exe");
        let (_, text) = run_bounded(&w32tm, &["/query", "/status"], Duration::from_secs(3))?;
        windows_time_synchronised(&text)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), windows)))]
    {
        None
    }
}

/// Reads `w32tm /query /status`: the Leap Indicator is 3 when the clock
/// is not synchronised.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_time_synchronised(text: &str) -> Option<bool> {
    let leap = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Leap Indicator:"))?
        .trim();
    Some(!leap.starts_with('3'))
}

/// The `time` check's head: what keeps this machine's clock.
pub(crate) fn time_service_words(
    synchronised: Option<bool>,
    programs: &[String],
) -> (Status, String, Option<String>) {
    let running = if programs.is_empty() {
        String::new()
    } else {
        format!(" ({} running)", programs.join(", "))
    };
    // ptp4l with phc2sys can keep the clock without the kernel's flag
    // showing it: not judged then.
    let by_ptp = programs.iter().any(|p| p == "phc2sys" || p == "timemaster");
    match synchronised {
        Some(false) if by_ptp => (
            Status::Skip,
            format!(
                "not judged: the kernel says the clock is not synchronised, but{running} may \
                 keep it without saying so"
            ),
            None,
        ),
        Some(true) => (
            Status::Ok,
            format!("this machine's clock is kept by a time service{running}"),
            None,
        ),
        Some(false) => (
            Status::Ok,
            format!(
                "this machine's clock is not kept by a time service{running}; audio does not \
                 need one"
            ),
            Some(
                format!(
                    "to keep it, turn on network time ({}): when this machine serves PTP, its \
                     time and UTC offset are otherwise marked as not traceable",
                    match std::env::consts::OS {
                        "linux" => "timedatectl set-ntp true",
                        "macos" => "System Settings, General, Date & Time: Set time automatically",
                        "windows" => "Settings, Time & language, Date & time: Set time automatically, then Sync now",
                        _ => "the system's time service",
                    }
                ),
            ),
        ),
        None => (
            Status::Skip,
            format!("not checked: this system does not say whether its clock is kept{running}"),
            None,
        ),
    }
}

// ------------------------------------------------------------- firewall

/// The ports Anyway uses, with what each is for.
pub(crate) const PORTS: [(u16, &str); 5] = [
    (319, "PTP event"),
    (320, "PTP general"),
    (5004, "audio, the default port"),
    (9875, "SAP announcements"),
    (5353, "multicast DNS, for RAVENNA"),
];

/// A firewalld zone's settings, from `firewall-cmd --list-all`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Zone {
    pub(crate) name: String,
    pub(crate) target: String,
    pub(crate) services: Vec<String>,
    pub(crate) ports: Vec<String>,
    pub(crate) protocols: Vec<String>,
    /// Rich rules not read (with a source or destination, a limit, or a
    /// form this check does not know): what they let in is not known.
    pub(crate) unread_rules: Vec<String>,
}

/// Reads a simple rich rule that accepts from anywhere into what it opens:
/// a port, a protocol or a service. `false` for any other rule.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_rich_rule(rule: &str, zone: &mut Zone) -> bool {
    let value = |key: &str| {
        let at = rule.find(key)? + key.len();
        let rest = &rule[at..];
        Some(rest[..rest.find('"')?].to_string())
    };
    let words: Vec<&str> = rule.split_whitespace().collect();
    if words.last() != Some(&"accept")
        || ["source", "destination", "limit", "log", "audit", "not"]
            .iter()
            .any(|w| words.contains(w))
    {
        return false;
    }
    if words.contains(&"port") {
        match (value("port port=\""), value("protocol=\"")) {
            (Some(port), Some(proto)) => zone.ports.push(format!("{port}/{proto}")),
            _ => return false,
        }
    } else if words.contains(&"protocol") {
        match value("protocol value=\"") {
            Some(proto) => zone.protocols.push(proto),
            None => return false,
        }
    } else if words.contains(&"service") {
        match value("service name=\"") {
            Some(name) => zone.services.push(name),
            None => return false,
        }
    } else {
        return false;
    }
    true
}

/// Reads `firewall-cmd --list-all` (or `--zone=Z --list-all`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn firewalld_zone(text: &str) -> Zone {
    let mut zone = Zone::default();
    let mut rules = Vec::new();
    let mut in_rules = false;
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            zone.name = line.split_whitespace().next().unwrap_or("").to_string();
            continue;
        }
        let trimmed = line.trim();
        if in_rules && trimmed.starts_with("rule") {
            rules.push(trimmed.to_string());
            continue;
        }
        if let Some(first) = trimmed.strip_prefix("rich rules:") {
            in_rules = true;
            if first.trim().starts_with("rule") {
                rules.push(first.trim().to_string());
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let words = || value.split_whitespace().map(str::to_string).collect();
        match key {
            "target" => zone.target = value.trim().to_string(),
            "services" => zone.services = words(),
            "ports" => zone.ports = words(),
            "protocols" => zone.protocols = words(),
            _ => {}
        }
    }
    for rule in rules {
        if !read_rich_rule(&rule, &mut zone) {
            zone.unread_rules.push(rule);
        }
    }
    zone
}

/// The UDP ports firewalld's own services of these names open (from the
/// service files firewalld ships: `ptp` is 319-320/udp, `mdns` 5353/udp).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn service_opens(service: &str, port: u16) -> bool {
    match service {
        "ptp" => port == 319 || port == 320,
        "mdns" => port == 5353,
        _ => false,
    }
}

/// Whether a `ports` entry (`5004/udp`, `1025-65535/udp`) lets in UDP `port`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn entry_opens(entry: &str, port: u16) -> bool {
    let Some((range, proto)) = entry.split_once('/') else {
        return false;
    };
    if proto != "udp" {
        return false;
    }
    let (low, high) = range.split_once('-').unwrap_or((range, range));
    match (low.parse::<u16>(), high.parse::<u16>()) {
        (Ok(low), Ok(high)) => (low..=high).contains(&port),
        _ => false,
    }
}

/// The `firewall` check from a firewalld zone.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn firewalld_check(zone: &Zone) -> Check {
    if zone.target == "ACCEPT" {
        return Check::new(
            "firewall",
            Status::Ok,
            format!(
                "firewalld zone {} lets everything in (target ACCEPT)",
                zone.name
            ),
        );
    }
    let mut closed = Vec::new();
    for (port, what) in PORTS {
        let open = zone.ports.iter().any(|e| entry_opens(e, port))
            || zone.services.iter().any(|s| service_opens(s, port));
        if !open {
            closed.push((port, what));
        }
    }
    let igmp = zone.protocols.iter().any(|p| p == "igmp");
    if closed.is_empty() && igmp {
        return Check::new(
            "firewall",
            Status::Ok,
            format!(
                "firewalld zone {} lets in UDP 319, 320, 5004, 9875, 5353 and IGMP",
                zone.name
            ),
        );
    }
    let mut lines: Vec<String> = closed
        .iter()
        .map(|(port, what)| format!("UDP {port} ({what}) is not let in"))
        .collect();
    if !zone.unread_rules.is_empty() {
        if !igmp {
            lines.push("IGMP is not let in".into());
        }
        return Check::new(
            "firewall",
            Status::Skip,
            format!(
                "not judged: firewalld zone {} has {} rich rule(s) this check does not read, \
                 which may let in what looks kept out",
                zone.name,
                zone.unread_rules.len()
            ),
        )
        .details(lines)
        .detail("let in UDP 319, 320, 5004, 9875 and 5353, and IGMP");
    }
    let mut fixes: Vec<String> = closed
        .iter()
        .map(|(port, _)| {
            format!(
                "sudo firewall-cmd --zone={} --add-port={port}/udp",
                zone.name
            )
        })
        .collect();
    if !igmp {
        lines.push(
            "IGMP is not let in: streams are then likely to stop after about a minute".into(),
        );
        fixes.push(format!(
            "sudo firewall-cmd --zone={} --add-protocol=igmp",
            zone.name
        ));
    }
    Check::new(
        "firewall",
        if !igmp || closed.iter().any(|(p, _)| *p == 319 || *p == 320) {
            Status::Fail
        } else {
            Status::Warn
        },
        format!(
            "firewalld zone {} keeps out part of what Anyway uses",
            zone.name
        ),
    )
    .details(lines)
    .fix(format!(
        "{} (add --permanent to each to keep it after a reload)",
        fixes.join("; ")
    ))
}

/// The `firewall` check on macOS, from `socketfilterfw`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn mac_firewall_check(global: &str, block_all: &str) -> Check {
    let on =
        global.contains("enabled") || global.contains("State = 1") || global.contains("State = 2");
    if !on {
        return Check::new(
            "firewall",
            Status::Ok,
            "the macOS application firewall is off",
        );
    }
    if block_all.contains("ENABLED") || block_all.to_ascii_lowercase().contains("block all enabled")
    {
        return Check::new(
            "firewall",
            Status::Fail,
            "the macOS application firewall blocks all incoming connections",
        )
        .fix("System Settings, Network, Firewall, Options: turn off \"Block all incoming connections\"");
    }
    Check::new(
        "firewall",
        Status::Ok,
        "the macOS application firewall is on; it asks once per program",
    )
    .detail("if you once answered Deny for `anyway`, allow it in System Settings, Network, Firewall, Options")
}

/// The `firewall` check on Windows: whether the profile of this network
/// (`category`) lets `program` receive, by `rules`. A rule that blocks goes
/// before every rule that allows, as in Windows.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_firewall_check(
    profiles: &[WindowsProfile],
    rules: &[WindowsRule],
    category: Option<&str>,
    program: &str,
) -> Check {
    let of = |status, words: String| Check::new("firewall", status, words);
    if profiles.is_empty() {
        return of(
            Status::Skip,
            "not checked: the Windows firewall's settings could not be read".into(),
        );
    }
    let wanted = category.map(|c| if c.starts_with("Domain") { "Domain" } else { c });
    let Some(profile) = wanted.and_then(|w| profiles.iter().find(|p| p.name() == w)) else {
        return of(
            Status::Skip,
            "not checked: the Windows firewall's profile for this network is not known".into(),
        );
    };
    let name = profile.name();
    if !profile.on {
        return of(
            Status::Ok,
            format!("the Windows firewall is off for this network ({name} profile)"),
        );
    }
    if profile.drops_all {
        return of(
            Status::Fail,
            format!("the Windows firewall drops everything that arrives on a {name} network"),
        )
        .detail("the rules for programs do not count while that is set")
        .fix(
            "Windows Security, Firewall & network protection, this network: turn off \"Blocks all \
             incoming connections\"",
        );
    }
    let here: Vec<&WindowsRule> = rules
        .iter()
        .filter(|r| r.profiles & profile.bit != 0)
        .collect();
    let command = net::windows_firewall_command(program, Some(name));
    let for_any = |allows: bool, port: u16| {
        let mut of_port = here.iter().filter(|r| r.allows == allows && r.is_for(port));
        of_port.next().copied()
    };
    if let Some((port, rule)) = PORTS
        .iter()
        .find_map(|(port, _)| Some((port, for_any(false, *port)?)))
    {
        return of(
            Status::Fail,
            format!(
                "a rule of the Windows firewall blocks UDP {port} for this program ({name} \
                 profile): \"{}\"",
                rule.name
            ),
        )
        .detail("a rule that blocks goes before every rule that allows; Windows makes one when its question is answered with Cancel")
        .fix(format!(
            "in wf.msc, Inbound Rules, switch off \"{}\"; then, in PowerShell as administrator, \
             unless a rule allows it: {command}",
            rule.name
        ));
    }
    let closed: Vec<String> = PORTS
        .iter()
        .filter(|(port, _)| profile.drops && for_any(true, *port).is_none())
        .map(|(port, what)| format!("UDP {port} ({what}) is not let in"))
        .collect();
    if !closed.is_empty() {
        let time = [319, 320].iter().any(|port| for_any(true, *port).is_none());
        return of(
            if time { Status::Fail } else { Status::Warn },
            format!("the Windows firewall has no rule that lets this program receive ({name} profile)"),
        )
        .details(closed)
        .detail("Windows drops what it does not let in without an error to the program; sending needs no rule")
        .fix(format!("in PowerShell as administrator: {command}"));
    }
    let mut check = of(
        Status::Ok,
        format!("the Windows firewall lets this program receive ({name} profile)"),
    );
    let mut limited: Vec<&WindowsRule> = Vec::new();
    for rule in PORTS.iter().filter_map(|(port, _)| for_any(true, *port)) {
        if !matches!(rule.from.as_str(), "*" | "") && !limited.contains(&rule) {
            limited.push(rule);
        }
    }
    for rule in limited {
        check = check.detail(format!("only from {}: \"{}\"", rule.from, rule.name));
    }
    check
}

// ---------------------------------------------------------------- ports

/// What binding one port found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PortState {
    /// Free.
    Free,
    /// Another program holds it, sharing it.
    Shared,
    /// Another program holds it and does not share it.
    Held,
    /// The system refused (a port below 1024 without permission).
    Refused,
    Other(String),
}

/// Tries the port: alone first, then shared, as Anyway binds it.
pub(crate) fn probe_port(port: u16) -> PortState {
    let address = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    match UdpSocket::bind(address) {
        Ok(_) => return PortState::Free,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return PortState::Refused,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
        Err(e) => return PortState::Other(e.to_string()),
    }
    match anyway_stream::net::open_receiver(
        Ipv4Addr::UNSPECIFIED,
        port,
        Ipv4Addr::UNSPECIFIED,
        false,
    ) {
        Ok(_) => PortState::Shared,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => PortState::Held,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => PortState::Refused,
        Err(e) => PortState::Other(e.to_string()),
    }
}

/// The `ports` check.
pub(crate) fn ports_check(states: &[(u16, &str, PortState)]) -> Check {
    let mut status = Status::Ok;
    let mut fix = None;
    let mut lines = Vec::new();
    for (port, what, state) in states {
        let words = match state {
            PortState::Free => "free".to_string(),
            PortState::Shared => {
                "in use by another program that shares it (as Anyway does)".to_string()
            }
            PortState::Held => {
                status = Status::Fail;
                fix = Some(if *port == 319 || *port == 320 {
                    "another PTP program holds the port (ptp4l or a vendor's service): only one program should take part in PTP on a machine; if you mean to run Anyway's PTP here, stop the other, or else follow its time".to_string()
                } else {
                    format!("stop the program that holds UDP {port}, or use another port where Anyway lets you choose")
                });
                "held by another program that does not share it".to_string()
            }
            PortState::Refused => {
                "not open to this program without permission (see `permissions`)".to_string()
            }
            PortState::Other(e) => format!("could not be tried ({e})"),
        };
        lines.push(format!("UDP {port} ({what}): {words}"));
    }
    let summary = match status {
        Status::Ok => "Anyway's ports can be used here".to_string(),
        _ => "a port Anyway needs is held by another program".to_string(),
    };
    let mut check = Check::new("ports", status, summary).details(lines);
    check.fix = fix;
    check
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_read_from_proc() {
        let status = "Name:\tanyway\nCapInh:\t0000000000000000\nCapEff:\t0000000000800400\n";
        let caps = effective_caps(status).unwrap();
        assert!(has_cap(caps, CAP_NET_BIND_SERVICE));
        assert!(has_cap(caps, CAP_SYS_NICE));
        assert!(!has_cap(caps, 13)); // CAP_NET_RAW
        assert_eq!(effective_caps("Name:\tx\n"), None);
    }

    #[test]
    fn the_permissions_check_gives_the_setcap_line() {
        let none = LinuxPermissions {
            caps: Some(0),
            unprivileged_port_start: Some(1024),
            root: false,
        };
        let check = linux_permissions_check(&none, "/opt/anyway");
        assert_eq!(check.status, Status::Fail);
        assert_eq!(
            check.fix.as_deref(),
            Some("sudo setcap cap_net_bind_service,cap_sys_nice+ep /opt/anyway")
        );
        let given = LinuxPermissions {
            caps: Some(1 << CAP_NET_BIND_SERVICE),
            ..none
        };
        let check = linux_permissions_check(&given, "/opt/anyway");
        assert_eq!(check.status, Status::Ok);
        assert!(check.details[0].contains("cap_sys_nice"));
        let open = LinuxPermissions {
            unprivileged_port_start: Some(0),
            ..none
        };
        assert_eq!(linux_permissions_check(&open, "x").status, Status::Ok);
        let root = LinuxPermissions { root: true, ..none };
        assert_eq!(linux_permissions_check(&root, "x").status, Status::Skip);
        let spaced = linux_permissions_check(&none, "/opt/my tools/anyway");
        assert_eq!(
            spaced.fix.as_deref(),
            Some("sudo setcap cap_net_bind_service,cap_sys_nice+ep '/opt/my tools/anyway'")
        );
    }

    #[test]
    fn firewalld_zones_are_read_and_graded() {
        let text =
            "FedoraWorkstation (default, active)\n  target: default\n  ingress-priority: 0\n  \
                    interfaces: eth0\n  services: dhcpv6-client mdns ssh\n  \
                    ports: 1025-65535/tcp 1025-65535/udp\n  protocols: \n";
        let zone = firewalld_zone(text);
        assert_eq!(zone.name, "FedoraWorkstation");
        assert_eq!(zone.services, vec!["dhcpv6-client", "mdns", "ssh"]);
        let check = firewalld_check(&zone);
        // 319 and 320 and IGMP are kept out; 5004, 9875 and 5353 are in.
        assert_eq!(check.status, Status::Fail);
        assert_eq!(check.details.len(), 3, "{check:?}");
        let fix = check.fix.unwrap();
        assert!(fix.contains("--zone=FedoraWorkstation --add-port=319/udp"));
        assert!(fix.contains("--add-protocol=igmp"));
        assert!(!fix.contains("5004"));

        let open = Zone {
            name: "z".into(),
            target: "default".into(),
            services: vec!["ptp".into()],
            ports: vec!["5004/udp".into(), "9875/udp".into(), "5353/udp".into()],
            protocols: vec!["igmp".into()],
            ..Zone::default()
        };
        assert_eq!(firewalld_check(&open).status, Status::Ok);
        let trusted = Zone {
            target: "ACCEPT".into(),
            ..Zone::default()
        };
        assert_eq!(firewalld_check(&trusted).status, Status::Ok);
        let ruled = firewalld_zone(
            "z (active)\n  target: default\n  services: ptp\n  ports: 5004/udp 9875/udp 5353/udp\n  \
             protocols: \n  rich rules: \n\trule protocol value=\"igmp\" accept\n",
        );
        assert_eq!(ruled.protocols, vec!["igmp"]);
        assert_eq!(firewalld_check(&ruled).status, Status::Ok, "{ruled:?}");
        let ported = firewalld_zone(
            "z\n  rich rules: rule family=\"ipv4\" port port=\"319-320\" protocol=\"udp\" accept\n",
        );
        assert_eq!(ported.ports, vec!["319-320/udp"]);
        let limited = firewalld_zone(
            "z\n  ports: \n  rich rules: \n\trule family=\"ipv4\" source address=\"192.0.2.0/24\" accept\n",
        );
        assert_eq!(limited.unread_rules.len(), 1);
        assert_eq!(firewalld_check(&limited).status, Status::Skip);
        let some = Zone {
            ports: vec!["319-320/udp".into()],
            protocols: vec!["igmp".into()],
            ..Zone::default()
        };
        assert_eq!(firewalld_check(&some).status, Status::Warn);
    }

    #[test]
    fn mac_and_windows_firewalls_are_graded() {
        assert_eq!(
            mac_firewall_check("Firewall is disabled. (State = 0)", "").status,
            Status::Ok
        );
        assert_eq!(
            mac_firewall_check("Firewall is enabled. (State = 1)", "Block all ENABLED!").status,
            Status::Fail
        );
        assert_eq!(
            mac_firewall_check("Firewall is enabled. (State = 1)", "Block all DISABLED!").status,
            Status::Ok
        );
    }

    #[test]
    fn the_windows_firewall_is_judged_by_its_rules_for_this_program() {
        let profile = |bit, on, drops_all| WindowsProfile {
            bit,
            on,
            drops: true,
            drops_all,
        };
        let profiles = [
            profile(1, true, true),
            profile(2, true, false),
            profile(4, false, false),
        ];
        let rule = |allows, profiles, ports: &str| WindowsRule {
            allows,
            profiles,
            ports: ports.into(),
            from: "*".into(),
            name: "Anyway bench".into(),
        };
        let program = r"C:\it's\anyway.exe";
        let of = |rules: &[WindowsRule], category| {
            windows_firewall_check(&profiles, rules, category, program)
        };
        // No rule, and one for another kind of network only.
        for rules in [vec![], vec![rule(true, 4, "*")]] {
            let check = of(&rules, Some("Private"));
            assert_eq!(check.status, Status::Fail);
            assert!(check.summary.contains("no rule"), "{}", check.summary);
            assert_eq!(
                check.fix.unwrap(),
                "in PowerShell as administrator: New-NetFirewallRule -DisplayName 'Anyway' \
                 -Direction Inbound -Action Allow -Profile Private -Program \
                 'C:\\it''s\\anyway.exe'"
            );
        }
        let all = rule(true, 2_147_483_647, "*");
        assert_eq!(
            of(std::slice::from_ref(&all), Some("Private")).status,
            Status::Ok
        );
        // PTP alone: audio is not let in.
        let some = of(&[rule(true, 2, "319-320")], Some("Private"));
        assert_eq!(some.status, Status::Warn);
        assert!(some.details[0].contains("5004"), "{:?}", some.details);
        // A rule that blocks wins.
        let blocked = of(&[all.clone(), rule(false, 2, "*")], Some("Private"));
        assert_eq!(blocked.status, Status::Fail);
        assert!(blocked.summary.contains("blocks"), "{}", blocked.summary);
        assert_eq!(
            of(&[all], Some("DomainAuthenticated")).status,
            Status::Fail,
            "everything is dropped there, whatever the rules say"
        );
        assert_eq!(of(&[], Some("Public")).status, Status::Ok, "off");
        assert_eq!(of(&[], None).status, Status::Skip);
        assert_eq!(
            windows_firewall_check(&[], &[], Some("Private"), program).status,
            Status::Skip
        );
    }

    #[test]
    fn windows_time_status_is_read() {
        let text = "Leap Indicator: 0(no warning)\nStratum: 3 (secondary reference)\n";
        assert_eq!(windows_time_synchronised(text), Some(true));
        assert_eq!(
            windows_time_synchronised("Leap Indicator: 3(not synchronized)\n"),
            Some(false)
        );
        assert_eq!(
            windows_time_synchronised("The service has not been started.\n"),
            None
        );
    }

    #[test]
    fn the_ports_check_names_a_held_ptp_port() {
        let states = vec![
            (319, "PTP event", PortState::Held),
            (5004, "audio", PortState::Free),
            (5353, "mDNS", PortState::Shared),
        ];
        let check = ports_check(&states);
        assert_eq!(check.status, Status::Fail);
        assert!(check.fix.unwrap().contains("ptp4l"));
        assert_eq!(check.details.len(), 3);
        let fine = ports_check(&[(5004, "audio", PortState::Free)]);
        assert_eq!(fine.status, Status::Ok);
    }

    #[test]
    #[cfg(unix)]
    fn a_program_past_its_limit_is_killed() {
        let start = Instant::now();
        assert_eq!(
            run_bounded("sleep", &["30"], Duration::from_millis(200)),
            None
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        let done = run_bounded("sh", &["-c", "echo out; exit 3"], Duration::from_secs(5));
        assert_eq!(done, Some((3, "out\n".to_string())));
        // A grandchild holding the output open does not hold the caller.
        let start = Instant::now();
        let held = run_bounded(
            "sh",
            &["-c", "sleep 30 & echo held"],
            Duration::from_millis(500),
        );
        assert_eq!(held.map(|(code, _)| code), Some(0));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_bounded_run_is_cut_off() {
        // A program that does not exist is not run.
        assert_eq!(
            run_bounded("anyway-doctor-no-such-program", &[], Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn the_time_service_words() {
        assert_eq!(
            time_service_words(Some(true), &["chronyd".into()]).0,
            Status::Ok
        );
        assert!(time_service_words(Some(true), &["chronyd".into()])
            .1
            .contains("(chronyd running)"));
        assert_eq!(time_service_words(Some(false), &[]).0, Status::Ok);
        assert!(time_service_words(Some(false), &[]).2.is_some());
        assert_eq!(
            time_service_words(Some(false), &["phc2sys".into(), "ptp4l".into()]).0,
            Status::Skip
        );
        assert_eq!(time_service_words(None, &[]).0, Status::Skip);
    }
}
