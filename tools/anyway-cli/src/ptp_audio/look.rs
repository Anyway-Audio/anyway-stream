// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The look before anything is changed, and again by the service at each
//! start: which card, whether its clock can follow, and what is in the way.

use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyway_stream::foot::Foot;
use anyway_stream::net;
use anyway_stream::phc_tools::linux::{
    arguments, look_for_steerers, runs_by_name, Steerer, PHC_STEERERS,
};
use anyway_stream::proto::text::shown;
use anyway_stream::ptp_look::{LeaderSeen, PtpLook};
use anyway_stream::timestamping::{check, plan, CardSetting, Refusal};

use super::careful;
use super::chrony;
use super::setup;
use super::words::{self, Stop};
use crate::Result;

const NETWORK: &str = "/sys/class/net";
const CLOCKS: &str = "/sys/class/ptp";

/// The service of `on`, as the lists of [`PHC_STEERERS`] name it.
const OWN_SERVICE: &str = "anyway ptp audio run";
/// Programs that set the time of day from a card's clock.
const TO_THE_COMPUTER: [&str; 2] = ["phc2sys", "anyway phc sys"];
/// More that keep PTP and may set a card's clock.
const OTHERS: [&str; 4] = ["gptp", "daemon_cl", "statime", "statime-linux"];
/// Programs that keep the time of day by NTP.
const TIME_KEEPERS: [&str; 5] = ["chronyd", "ntpd", "ntpsec", "openntpd", "systemd-timesyn"];
/// Services that would, once they start.
const UNITS: [&str; 5] = ["ptp4l*", "phc2sys*", "ts2phc*", "timemaster*", "statime*"];

/// A network card whose clock can follow a leader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub(super) interface: String,
    /// The number of its clock: `/dev/ptpN`. Another at the next start,
    /// perhaps.
    pub(super) clock: u32,
    /// Where the card sits, as the system names it: the same at each start.
    pub(super) place: String,
    /// Other interfaces with the same clock.
    pub(super) shared_with: Vec<String>,
    /// How its stamps are set now.
    pub(super) setting: CardSetting,
}

impl Card {
    /// The clock's file.
    pub(super) fn device(&self) -> String {
        format!("/dev/ptp{}", self.clock)
    }
}

/// The interface's first IPv4 address.
pub(super) fn address(interface: &str) -> Option<Ipv4Addr> {
    let all = net::interfaces();
    all.into_iter()
        .find_map(|(n, a)| (n == interface).then_some(a))
}

fn is_wireless(interface: &str) -> bool {
    let of = Path::new(NETWORK).join(interface);
    of.join("wireless").exists() || of.join("phy80211").exists()
}

/// The wired network cards here, by name.
fn wired() -> Vec<String> {
    let all = std::fs::read_dir(NETWORK).into_iter().flatten().flatten();
    let mut names: Vec<String> = all
        .filter(|entry| {
            let path = entry.path();
            let ethernet = std::fs::read_to_string(path.join("type"));
            path.join("device").exists() && ethernet.is_ok_and(|t| t.trim() == "1")
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !is_wireless(name))
        .collect();
    names.sort();
    names
}

/// The interface to use: the one `given`, or the only wired one. It never
/// guesses among several.
pub(super) fn choose(given: Option<String>) -> std::result::Result<String, Stop> {
    match given {
        Some(name) => Ok(name),
        None => only_one(wired()),
    }
}

fn only_one(mut names: Vec<String>) -> std::result::Result<String, Stop> {
    match names.len() {
        0 => Err(Stop::NoWiredCard),
        1 => Ok(names.remove(0)),
        _ => Err(Stop::SeveralCards { names }),
    }
}

/// Whether a file in `/sys` holds a number above 0.
fn above_zero(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(|number| number > 0)
}

/// Refuses a clock on which virtual ones run, by the list of clocks `all`.
fn virtual_clocks(all: &Path, clock: u32) -> std::result::Result<(), Stop> {
    if above_zero(&all.join(format!("ptp{clock}/n_vclocks"))) {
        return Err(Stop::VirtualClocks {
            device: format!("/dev/ptp{clock}"),
        });
    }
    Ok(())
}

/// Where the card of clock `n` sits: the name of the device the clock is
/// part of (`0000:01:00.0`, `1f00100000.ethernet`).
fn place(n: u32) -> Option<String> {
    let device = std::fs::canonicalize(format!("{CLOCKS}/ptp{n}/device")).ok()?;
    Some(device.file_name()?.to_str()?.to_string())
}

/// The clock that is part of the device at `place` now.
pub(super) fn clock_at(place_wanted: &str) -> Option<u32> {
    let all = std::fs::read_dir(CLOCKS).ok()?.flatten();
    let numbers = all.filter_map(|e| e.file_name().to_str()?.strip_prefix("ptp")?.parse().ok());
    let mut numbers: Vec<u32> = numbers.collect();
    numbers.sort_unstable();
    numbers
        .into_iter()
        .find(|n| place(*n).as_deref() == Some(place_wanted))
}

/// The interfaces whose clock is number `clock`, by name.
pub(super) fn interfaces_of(clock: u32) -> Vec<String> {
    let mut all = wired();
    all.retain(|name| check::clock_of(name) == Some(clock));
    all
}

/// Which of `named`, the interfaces of one card, is the one that was called
/// `known`: that one, or the only one, or the only one that is `set` as it was.
pub(super) fn which(named: Vec<String>, known: &str, set: &dyn Fn(&str) -> bool) -> Option<String> {
    if named.len() <= 1 || named.iter().any(|name| name == known) {
        let same = |name: &String| name == known;
        return named
            .iter()
            .find(|name| same(name))
            .or(named.first())
            .cloned();
    }
    let mut so_set = named.into_iter().filter(|name| set(name));
    let first = so_set.next()?;
    so_set.next().is_none().then_some(first)
}

/// Whether a udev rule can name `place`, letter by letter.
fn is_plain(place: &str) -> bool {
    let good = |b: u8| b.is_ascii_alphanumeric() || b":._-".contains(&b);
    !place.is_empty() && place.bytes().all(good)
}

/// The card of `interface`, if its clock can follow a leader.
pub(super) fn card(interface: &str) -> std::result::Result<Card, Stop> {
    let name = || interface.to_string();
    let known = !interface.is_empty() && !interface.contains('/') && !interface.starts_with('.');
    if !known || !Path::new(NETWORK).join(interface).exists() {
        return Err(Stop::NoInterface { interface: name() });
    }
    if is_wireless(interface) {
        return Err(Stop::Wireless { interface: name() });
    }
    let no_stamps = |why: Refusal| Stop::NoStamps {
        interface: name(),
        detail: why.explain(),
    };
    let report = check::inspect_named(interface).map_err(|error| Stop::NoStamps {
        interface: name(),
        detail: error.to_string(),
    })?;
    let caps = report
        .capabilities
        .map_err(|errno| no_stamps(Refusal::NoCapabilities(errno)))?;
    let clock = caps.phc_index.filter(|_| caps.hardware());
    let clock = clock.ok_or_else(|| Stop::NoClock { interface: name() })?;
    let setting = report
        .setting
        .map_err(|errno| no_stamps(Refusal::SettingUnreadable(errno)))?;
    plan(caps, Some(setting), false).map_err(no_stamps)?;
    virtual_clocks(Path::new(CLOCKS), clock)?;
    let place = place(clock).unwrap_or_default();
    for name in [interface, &place] {
        if !is_plain(name) {
            return Err(Stop::OddName { name: name.into() });
        }
    }
    let same_clock = |other: &String| check::clock_of(other) == Some(clock);
    Ok(Card {
        interface: name(),
        clock,
        place,
        shared_with: wired()
            .into_iter()
            .filter(|other| other != interface && same_clock(other))
            .collect(),
        setting,
    })
}

/// What is in the way of the card's clock, and whether everything could be
/// seen.
#[derive(Debug, Default)]
pub(super) struct InTheWay {
    pub(super) stops: Vec<Stop>,
    /// Some of it may be hidden from this user.
    pub(super) hidden: bool,
}

/// A program found running, by what it does.
fn program(found: Steerer) -> Stop {
    let (program, pid) = (found.name, found.pid);
    if TO_THE_COMPUTER.contains(&program.as_str()) {
        Stop::SetsTheComputer { program, pid }
    } else {
        Stop::SetsTheCard { program, pid }
    }
}

/// The programs to look for. `ours`: the service of `on` may run, and is no
/// stranger.
fn strangers(ours: bool) -> Vec<&'static str> {
    let all = PHC_STEERERS.iter().chain(&TO_THE_COMPUTER).chain(&OTHERS);
    all.copied()
        .filter(|entry| !(ours && *entry == OWN_SERVICE))
        .collect()
}

/// Looks for programs and settings that would fight with the service.
/// `ours`: see [`strangers`].
pub(super) fn in_the_way(card: &Card, ours: bool) -> InTheWay {
    let (running, hidden) = look_for_steerers(&strangers(ours));
    let mut found = InTheWay {
        stops: running.into_iter().map(program).collect(),
        hidden: hidden.is_some(),
    };
    let mut interfaces = card.shared_with.clone();
    interfaces.push(card.interface.clone());
    let device = std::fs::canonicalize(card.device()).unwrap_or_else(|_| card.device().into());
    let is_clock = |named: &Path| {
        named == device || std::fs::canonicalize(named).is_ok_and(|real| real == device)
    };
    let chrony = chrony::read(Path::new("/"), &chronyd_files(), &interfaces, &is_clock);
    found.hidden |= !chrony.unread.is_empty();
    found.stops.extend(chrony.clashes.into_iter().map(|clash| {
        let (file, line) = (clash.file.display().to_string(), clash.line);
        match clash.how {
            chrony::Use::TimeOfDay => Stop::ChronyTimeOfDay { file, line },
            chrony::Use::Stamps => Stop::ChronyStamps { file, line },
        }
    }));
    found
}

/// The settings a running chronyd was given.
fn chronyd_files() -> Vec<PathBuf> {
    let (running, _) = look_for_steerers(&["chronyd"]);
    let given = |found: Steerer| {
        let all = arguments(found.pid);
        chrony::files_given(&all.iter().map(String::as_str).collect::<Vec<_>>())
    };
    running.into_iter().flat_map(given).collect()
}

/// Services that start with the computer and would set the card's clock.
fn will_start(running: &[Stop]) -> Vec<Stop> {
    let mut list = careful::command("systemctl");
    list.args([
        "list-unit-files",
        "--no-legend",
        "--plain",
        "--state=enabled",
    ])
    .args(UNITS);
    let listed = careful::run(list, Duration::from_secs(20)).unwrap_or_default();
    let runs = |unit: &str| {
        running.iter().any(|stop| {
            matches!(stop, Stop::SetsTheCard { program, .. } | Stop::SetsTheComputer { program, .. }
                if unit.starts_with(program.as_str()))
        })
    };
    units(&listed)
        .into_iter()
        .filter(|unit| !runs(unit))
        .map(|unit| Stop::WillStart { unit })
        .collect()
}

fn units(listed: &str) -> Vec<String> {
    let names = listed.lines().filter_map(|l| l.split_whitespace().next());
    names.map(str::to_string).collect()
}

/// Whom the card would follow.
#[derive(Debug)]
enum Heard {
    /// Not looked for: this user may not open PTP's ports.
    NotAllowed,
    NotLooked(String),
    Nobody {
        elsewhere: Vec<u8>,
    },
    Leader(Box<LeaderSeen>),
}

fn listen(address: Ipv4Addr, domain: u8) -> Heard {
    let look = match Foot::at(address).and_then(|foot| PtpLook::start(&foot)) {
        Ok(look) => look,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Heard::NotAllowed
        }
        Err(error) => return Heard::NotLooked(error.to_string()),
    };
    while !look.done() && !crate::stopped() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let leaders = look.leaders();
    let elsewhere = leaders.iter().map(|leader| leader.domain).collect();
    match leaders.into_iter().find(|leader| leader.domain == domain) {
        Some(leader) => Heard::Leader(Box::new(leader)),
        None => Heard::Nobody { elsewhere },
    }
}

/// One line of the list that is shown before anything is done.
fn row(name: &str, value: &str) -> String {
    format!("{name:<17} {value}\n")
}

fn leader_rows(heard: &Heard, domain: u8) -> String {
    match heard {
        Heard::Leader(leader) => {
            let mut rows = row(
                "Leader",
                &format!("{}, domain {domain}", leader.announce.grandmaster),
            );
            let date = match leader.ahead_ns {
                Some(ahead_ns) => format!(
                    "{}: used for audio only, not for the time of day",
                    words::date(net::local_now_ns().saturating_add(ahead_ns))
                ),
                None => "not known: it sends no time".into(),
            };
            rows += &row("Leader's date", &date);
            rows
        }
        Heard::Nobody { elsewhere } if elsewhere.is_empty() => {
            row("Leader", &format!("nobody heard in domain {domain}"))
        }
        Heard::Nobody { elsewhere } => {
            let all: Vec<String> = elsewhere.iter().map(u8::to_string).collect();
            let all = all.join(", ");
            row(
                "Leader",
                &format!("nobody heard in domain {domain}, but in domain {all} (--domain)"),
            )
        }
        Heard::NotAllowed => row("Leader", "not looked for: that needs root (sudo)"),
        Heard::NotLooked(why) => row("Leader", &format!("not looked for ({why})")),
    }
}

/// What the look found: the text to show, and the card if nothing stops it.
pub(super) struct Looked {
    pub(super) text: String,
    pub(super) card: Option<Card>,
}

/// Looks at everything, for a set-up on the interface `given` (or the only
/// wired one) in `domain`. `ours`: the service may run already. Changes
/// nothing, and sends nothing.
pub(super) fn look(given: Option<String>, domain: u8, ours: bool) -> Looked {
    let mut text = format!("{}\n", words::WHO_NEEDS_IT);
    if runs_by_name(&["anyway-route"]) {
        let _ = writeln!(text, "{}", words::ROUTE_RUNS);
    }
    text.push('\n');
    let card = match choose(given).and_then(|interface| card(&interface)) {
        Ok(card) => card,
        Err(stop) => {
            text += &stop.lines();
            return Looked { text, card: None };
        }
    };
    let device = card.device();
    text += &row(
        "Network card",
        &format!("{}, has its own clock ({device})", card.interface),
    );
    if let Some(other) = card.shared_with.first() {
        text += &row(
            "",
            &format!("{other} shares this clock. It can follow one network only"),
        );
    }
    let address = address(&card.interface);
    let mut way = in_the_way(&card, ours);
    let more = will_start(&way.stops);
    way.stops.extend(more);
    text += &match address {
        Some(address) if way.stops.is_empty() && !ours => {
            leader_rows(&listen(address, domain), domain)
        }
        Some(_) => String::new(),
        None => row(
            "Leader",
            "not looked for: no IPv4 address on this interface now",
        ),
    };
    let keepers = look_for_steerers(&TIME_KEEPERS).0;
    let keepers: std::collections::BTreeSet<String> =
        keepers.into_iter().map(|found| found.name).collect();
    let keepers: Vec<String> = keepers.into_iter().collect();
    let keepers = match keepers.is_empty() {
        true => "not touched (no NTP program was seen here)".to_string(),
        false => format!("stays with {}, not touched", keepers.join(", ")),
    };
    text += &row("Time of day", &keepers);
    let found = match (way.stops.is_empty(), way.hidden) {
        (true, false) => "nothing found",
        (true, true) => "nothing found, but not everything could be seen",
        (false, _) => "see below",
    };
    text += &row("In the way", found);
    for stop in &way.stops {
        let _ = write!(text, "\n{}", stop.lines());
    }
    Looked {
        card: way.stops.is_empty().then_some(card),
        text: text.lines().map(|l| shown(l).to_string() + "\n").collect(),
    }
}

/// `anyway ptp audio`: looks and changes nothing.
pub(super) fn command(given: Option<String>, domain: Option<u8>) -> Result<i32> {
    if let Some(installed) = setup::installed()? {
        tell!(
            "It is set up here, on {}: anyway ptp audio status says how it stands.",
            shown(&installed.interface)
        );
        return Ok(0);
    }
    let looked = look(given, domain.unwrap_or(0), false);
    tell!("{}", looked.text.trim_end_matches('\n'));
    tell!();
    match looked.card {
        None => {
            tell!("Nothing was changed.");
            Ok(3)
        }
        Some(card) => {
            tell!("{}", setup::would_do(&card));
            tell!("Nothing was changed. To set it up: sudo anyway ptp audio on");
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_never_guesses_among_several_cards() {
        let names = |all: &[&str]| all.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(only_one(names(&["eth0"])).unwrap(), "eth0");
        assert_eq!(only_one(vec![]), Err(Stop::NoWiredCard));
        let several = only_one(names(&["eth0", "eth1"])).unwrap_err();
        assert!(several.lines().contains("--interface eth0"), "{several:?}");
    }

    #[test]
    fn an_interface_that_is_not_there_or_has_no_clock_is_refused() {
        for name in ["", "../x", ".", "nowhere0"] {
            assert!(
                matches!(card(name), Err(Stop::NoInterface { .. })),
                "{name}"
            );
        }
        assert!(matches!(card("lo"), Err(Stop::NoClock { .. })));
    }

    #[test]
    fn only_a_place_a_rule_can_name_is_taken() {
        for good in [
            "0000:01:00.0",
            "1f00100000.ethernet",
            "netdevsim10",
            "2-1:1.0",
        ] {
            assert!(is_plain(good), "{good}");
        }
        for bad in ["", "a b", "a\"", "a*", "a\n", "[a]"] {
            assert!(!is_plain(bad), "{bad}");
        }
    }

    #[test]
    fn programs_are_told_apart_by_what_they_do() {
        let of = |name: &str| {
            program(Steerer {
                pid: 1,
                name: name.into(),
            })
        };
        assert!(matches!(of("ptp4l"), Stop::SetsTheCard { .. }));
        assert!(matches!(of("anyway phc gnss"), Stop::SetsTheCard { .. }));
        assert!(matches!(of("phc2sys"), Stop::SetsTheComputer { .. }));
        assert!(matches!(of("anyway phc sys"), Stop::SetsTheComputer { .. }));
        // The service is no stranger to itself, and is one to a first `on`.
        assert!(strangers(false).contains(&OWN_SERVICE));
        let beside = strangers(true);
        assert!(!beside.contains(&OWN_SERVICE));
        for entry in ["ptp4l", "phc2sys", "statime", "anyway phc sys"] {
            assert!(beside.contains(&entry), "{entry}");
        }
    }

    #[test]
    fn a_clock_with_virtual_ones_on_it_is_refused() {
        let all = std::env::temp_dir().join(format!("anyway-vclocks-{}", std::process::id()));
        for (clock, number) in [(0, "0\n"), (1, "4\n")] {
            let folder = all.join(format!("ptp{clock}"));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("n_vclocks"), number).unwrap();
        }
        assert_eq!(virtual_clocks(&all, 0), Ok(()));
        assert_eq!(virtual_clocks(&all, 2), Ok(()));
        let device = "/dev/ptp1".to_string();
        assert_eq!(virtual_clocks(&all, 1), Err(Stop::VirtualClocks { device }));
        std::fs::remove_dir_all(all).unwrap();
    }

    #[test]
    fn a_card_is_found_again_under_another_name() {
        let names = |all: &[&str]| all.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let no = |_: &str| false;
        let lan1 = |name: &str| name == "lan1";
        assert_eq!(which(vec![], "eth0", &no), None);
        assert_eq!(
            which(names(&["lan0"]), "eth0", &no).as_deref(),
            Some("lan0")
        );
        let two = || names(&["lan0", "lan1"]);
        assert_eq!(which(two(), "lan0", &lan1).as_deref(), Some("lan0"));
        assert_eq!(which(two(), "eth0", &lan1).as_deref(), Some("lan1"));
        assert_eq!(which(two(), "eth0", &no), None);
        assert_eq!(which(two(), "eth0", &|_| true), None);
    }

    #[test]
    fn units_are_read_from_systemctls_list() {
        let listed = "ptp4l.service enabled disabled\nts2phc.service  enabled enabled\n\n";
        assert_eq!(units(listed), ["ptp4l.service", "ts2phc.service"]);
    }
}
