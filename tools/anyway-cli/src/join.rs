// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One clock for the networks this computer stands in. `anyway ptp-look`
//! says who gives the time in each, and what would happen if the first's were
//! given to the other; it only listens. `anyway ptp --lead-on` gives it, to one
//! or to several.

use std::io::{BufRead, BufReader};
use std::net::Ipv4Addr;
use std::sync::mpsc;
use std::time::Duration;

use anyway_stream::foot::{Foot, LINUX_SO_FAR};
use anyway_stream::leading_port::{
    Answer, ComesBack, JumpDoubt, LeadConfig, LeadRefusal, LeadState, LeadStatus, LeadWhy, Question,
};
use anyway_stream::net::LinkKind;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_look::{LeaderSeen, PtpLook, Winner};
use anyway_stream::ptp_service::{LeadLine, LeadQuestion, LeadingPort, LeadsStatus, PtpService};

use crate::Result;

/// The two feet of a join, or why this computer cannot make it.
pub(crate) fn feet(home: Ipv4Addr, other: Ipv4Addr) -> Result<[Foot; 2]> {
    let feet = [Foot::at(home)?, Foot::at(other)?];
    let [home, other] = &feet;
    if home.index == other.index {
        return Err("the two addresses are on one interface".into());
    }
    if home.same_subnet(other) {
        return Err(format!(
            "{} and {} are in one subnet: the two networks need different ones",
            home.address, other.address
        )
        .into());
    }
    Ok(feet)
}

/// A time apart, in the unit that suits it.
pub(crate) fn apart(ns: i64) -> String {
    let ns = ns.unsigned_abs() as f64;
    match ns {
        ns if ns < 1e6 => format!("{:.1} µs", ns / 1e3),
        ns if ns < 1e9 => format!("{:.1} ms", ns / 1e6),
        ns => format!("{:.1} s", ns / 1e9),
    }
}

fn leader_line(foot: &Foot, leader: Option<&LeaderSeen>) -> String {
    let at = format!("{} ({})", foot.name, foot.address);
    let Some(leader) = leader else {
        return format!("{at}: no clock");
    };
    let a = &leader.announce;
    let time = match leader.ahead_ns {
        Some(_) => "",
        None => ", and sends no Syncs",
    };
    format!(
        "{at}: {} leads{time}, grandmaster {} (priority {}/{}, class {}, accuracy 0x{:02x}, \
         steps {})",
        leader.port.clock,
        a.grandmaster,
        a.priority1,
        a.priority2,
        a.clock_class,
        a.clock_accuracy,
        a.steps_removed
    )
}

/// What giving the first network's time to the second would do.
fn verdict(home: Option<&LeaderSeen>, other: Option<&LeaderSeen>) -> String {
    let Some(home) = home else {
        return "The first network has no clock whose time could be given".to_string();
    };
    if home.ahead_ns.is_none() {
        return "The first network's clock sends no Syncs: there is no time to give".to_string();
    }
    let Some(other) = other else {
        return "The second network has no clock: it would get the first's".to_string();
    };
    // Any identity stands for this computer: it decides nothing between two
    // grandmasters.
    match home.against(ClockIdentity([0xff; 8]), other) {
        Winner::Home => match home.ahead_of(other) {
            Some(ns) => format!(
                "The second network would follow the first's clock, and its time would move by {}",
                apart(ns)
            ),
            None => "The second network would follow the first's clock".to_string(),
        },
        Winner::Other => "The second network would keep its own clock: to change that, give the \
                          first's a lower priority1"
            .to_string(),
        Winner::SameClock => "Both networks run on one clock already".to_string(),
        Winner::OneNetwork => "Both ports are in one network".to_string(),
        _ => "This version cannot say which clock would win".to_string(),
    }
}

/// `anyway ptp-look`.
pub(crate) fn look(home: Ipv4Addr, other: Ipv4Addr, domain: u8, stop: fn() -> bool) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(LINUX_SO_FAR.into());
    }
    let feet = feet(home, other)?;
    for foot in &feet {
        if foot.link_kind() == LinkKind::Wireless {
            println!("{} is on Wi-Fi: no clock is passed on there", foot.name);
        }
    }
    let looks = [PtpLook::start(&feet[0])?, PtpLook::start(&feet[1])?];
    println!("Listening for PTP clocks in two networks, sending none");
    while !stop() && !looks.iter().all(PtpLook::done) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let seen = looks.each_ref().map(PtpLook::leaders);
    let mut here = [None, None];
    for ((foot, leaders), here) in feet.iter().zip(&seen).zip(&mut here) {
        *here = leaders.iter().find(|leader| leader.domain == domain);
        println!("{}", leader_line(foot, *here));
        for leader in leaders.iter().filter(|leader| leader.domain != domain) {
            println!(
                "  and in PTP domain {}: {} leads",
                leader.domain, leader.port.clock
            );
        }
    }
    println!("{}", verdict(here[0], here[1]));
    Ok(())
}

/// What `anyway ptp` is asked to give the other networks.
#[derive(Debug, Clone)]
pub(crate) struct LeadOn {
    pub(crate) addresses: Vec<Ipv4Addr>,
    pub(crate) ask: bool,
    pub(crate) unattended: bool,
    pub(crate) path_trace: bool,
    pub(crate) step_rule: bool,
}

/// The time given to further networks beside `anyway ptp`, and what is said of
/// it.
pub(crate) struct Joined {
    /// In the order given. With one, what is said names no network.
    ports: Vec<LeadingPort>,
    cursors: Vec<u64>,
    /// The questions as they were printed: what an answer is to.
    asked: Vec<LeadQuestion>,
    /// Those that were asked the last time, and whether a port changed since
    /// its lines were printed: the ports find out one after the other, and
    /// what they do is printed once all have.
    before: Vec<LeadQuestion>,
    changed: bool,
    also: Vec<Option<String>>,
    answers: mpsc::Receiver<String>,
}

impl Joined {
    pub(crate) fn start(service: &PtpService, home: Ipv4Addr, lead: &LeadOn) -> Result<Joined> {
        if !cfg!(target_os = "linux") {
            return Err(LINUX_SO_FAR.into());
        }
        let mut config = LeadConfig::default();
        if lead.ask {
            config.comes_back = ComesBack::Ask;
        }
        config.unattended = lead.unattended;
        config.path_trace = lead.path_trace;
        if !lead.step_rule {
            config.step_limit = None;
        }
        let mut ports = Vec::with_capacity(lead.addresses.len());
        for address in &lead.addresses {
            let [_, foot] = feet(home, *address)?;
            ports.push(service.lead_on(&foot, config.clone())?);
        }
        let (said, answers) = mpsc::channel();
        // It ends with the program: a read of the terminal cannot be cut short.
        std::thread::Builder::new()
            .name("answers".into())
            .spawn(move || {
                let mut input = BufReader::new(std::io::stdin());
                while !input.buffer().is_empty() || in_front() {
                    let mut line = String::new();
                    match input.read_line(&mut line) {
                        Ok(1..) if said.send(line).is_ok() => {}
                        _ => break,
                    }
                }
            })?;
        Ok(Joined {
            cursors: vec![0; ports.len()],
            also: vec![None; ports.len()],
            ports,
            asked: Vec::new(),
            before: Vec::new(),
            changed: false,
            answers,
        })
    }

    /// What is new, as lines; takes the answers typed since. They are to what
    /// was printed before: taken first, so that none is to a question that
    /// nobody has read.
    pub(crate) fn lines(&mut self, service: &PtpService) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(typed) = self.answers.try_recv() {
            match self.answer(typed.trim()) {
                Ok(true) => {}
                Ok(false) => lines.push("  that is not what is asked now".to_string()),
                Err(why) => lines.push(why.to_string()),
            }
        }
        let one = self.ports.len() == 1;
        let mut changed = false;
        for (port, cursor) in self.ports.iter().zip(&mut self.cursors) {
            let status = port.status();
            for change in port.changes(cursor) {
                changed = true;
                if one {
                    lines.push(format!("other network: {}", why_words(change.why, &status)));
                }
            }
        }
        let leads = service.leads();
        if self.changed && !changed && !one {
            lines.extend(status_lines(&leads));
        }
        self.changed = changed;
        let settled = one || leads.asked == self.before;
        self.before.clone_from(&leads.asked);
        // Also when only the figure is another one: a yes is to what is read.
        let new = |now: &&LeadQuestion| settled && !self.asked.contains(now);
        for question in leads.asked.iter().filter(new) {
            let networks = addresses(&leads, &question.ports);
            let words = question_words(question.question, &networks, one);
            let answers = match networks.first().filter(|_| leads.asked.len() > 1) {
                Some(address) => format!("yes {address} or no {address}"),
                None => "yes or no".to_string(),
            };
            lines.push(format!("  {words} ({answers})"));
        }
        if settled {
            self.asked = leads.asked;
        }
        for (port, said) in self.ports.iter().zip(&mut self.also) {
            let also = also_words(&port.status());
            if also != *said {
                let at = |line| match one {
                    true => line,
                    false => format!("  {}:{line}", port.foot().address),
                };
                lines.extend(also.clone().map(at));
                *said = also;
            }
        }
        lines
    }

    /// Gives an answer as it was typed to the port or ports it is for, and
    /// whether it counted.
    fn answer(&self, typed: &str) -> std::result::Result<bool, String> {
        let numbers: Vec<(Ipv4Addr, u16, LeadState)> = self
            .ports
            .iter()
            .map(|port| {
                let status = port.status();
                (port.foot().address, status.port.port, status.state)
            })
            .collect();
        let (answer, to) = answer_to(typed, &self.asked, &numbers)?;
        let ports = || self.ports.iter().zip(&numbers);
        let mut counted = false;
        for (port, _) in ports().filter(|(_, (_, number, _))| to.contains(number)) {
            counted |= port.answer(answer);
        }
        Ok(counted)
    }

    /// The lines of `--measure`, one for each network.
    pub(crate) fn measure_lines(&self) -> Vec<String> {
        let one = self.ports.len() == 1;
        let line = |port: &LeadingPort| match one {
            true => measure_line(port),
            false => format!("{} lead_on={}", measure_line(port), port.foot().address),
        };
        self.ports.iter().map(line).collect()
    }
}

fn measure_line(port: &LeadingPort) -> String {
    let status = port.status();
    let some = |value: Option<String>| value.unwrap_or("-".to_string());
    let left = port.departure_stamps();
    format!(
        "measure-lead state={:?} grandmaster={} steps={} accuracy={} spread_ns={} jump_ns={} \
         delay_reqs_refused={} from_elsewhere={} tx_kernel={} tx_middle={}",
        status.state,
        some(status.announces.map(|a| a.grandmaster.to_string())),
        some(status.announces.map(|a| a.steps_removed.to_string())),
        some(
            status
                .announces
                .map(|a| format!("0x{:02x}", a.clock_accuracy))
        ),
        status.spread_ns,
        some(status.jump_ns.map(|ns| ns.to_string())),
        status.delay_reqs_refused,
        port.from_elsewhere(),
        left.kernel,
        left.middle,
    )
}

/// What all the networks led get now: a line for each.
fn status_lines(leads: &LeadsStatus) -> Vec<String> {
    let line = |line: &LeadLine| {
        let address = line.foot.address.to_string();
        let words = why_words(line.status.why, &line.status);
        format!("  {address:<15} {words}")
    };
    let head = "other networks:".to_string();
    std::iter::once(head)
        .chain(leads.ports.iter().map(line))
        .collect()
}

/// The addresses of the ports with these numbers.
fn addresses(leads: &LeadsStatus, numbers: &[u16]) -> Vec<Ipv4Addr> {
    let asked = |line: &&LeadLine| numbers.contains(&line.status.port.port);
    let ports = leads.ports.iter().filter(asked);
    ports.map(|line| line.foot.address).collect()
}

/// What was typed, as an answer to a question that was printed, and the
/// numbers of the ports it is for. A yes goes to one port that asks: it is one
/// for all that ask the same. `ports` are all there are: address, number,
/// state.
fn answer_to(
    typed: &str,
    printed: &[LeadQuestion],
    ports: &[(Ipv4Addr, u16, LeadState)],
) -> std::result::Result<(Answer, Vec<u16>), String> {
    let mut words = typed.split_whitespace();
    let yes = match words.next() {
        Some("yes") => true,
        Some("no") => false,
        _ => return Err("  the answers are yes and no".to_string()),
    };
    let named = words.next();
    if words.next().is_some() {
        return Err("  the answers are yes and no, and one network's address".to_string());
    }
    let port = match named {
        Some(named) => {
            let known = |(address, ..): &&(Ipv4Addr, u16, LeadState)| named == address.to_string();
            let port = ports.iter().find(known);
            Some(port.ok_or(format!("  no network is led at {named}"))?)
        }
        // With one network there is no other to be meant.
        None if ports.len() == 1 => ports.first(),
        None => None,
    };
    let question = match port {
        Some((_, number, _)) => printed.iter().find(|asked| asked.ports.contains(number)),
        None if printed.len() > 1 => {
            return Err("  several things are asked: say yes or no with an address".to_string());
        }
        None => printed.first(),
    };
    match (question, port) {
        (Some(asked), _) if yes => Ok((
            Answer::Yes(asked.question),
            asked.ports.first().copied().into_iter().collect(),
        )),
        (Some(asked), _) => Ok((Answer::NotNow, asked.ports.clone())),
        (None, Some((_, number, LeadState::Off))) if yes => Ok((Answer::Join, vec![*number])),
        (None, Some((_, number, _))) if !yes => Ok((Answer::NotNow, vec![*number])),
        _ => Err("  nothing is asked".to_string()),
    }
}

/// Waits for something to read on standard input, and until it may be read:
/// in the background of a terminal the system stops a program that reads, and
/// the clock with it. False when it cannot be told.
#[cfg(unix)]
fn in_front() -> bool {
    loop {
        // SAFETY: both only ask about the terminal and this process.
        let (front, own) = unsafe { (libc::tcgetpgrp(0), libc::getpgrp()) };
        // -1: no terminal, or not this session's. Nobody is stopped then.
        if front == -1 || front == own {
            let mut input = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one live pollfd. Not for long: the program may be put in
            // the background meanwhile.
            match unsafe { libc::poll(&mut input, 1, 200) } {
                0 => continue,
                1.. => return true,
                _ => return false,
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(not(unix))]
fn in_front() -> bool {
    true
}

/// Why the port is in its state, for people.
fn why_words(why: LeadWhy, status: &LeadStatus) -> String {
    match why {
        LeadWhy::Ended => "not joined".to_string(),
        LeadWhy::Refused(LeadRefusal::Wireless) => {
            "Wi-Fi cannot pass the clock on: use a cable".to_string()
        }
        LeadWhy::Refused(_) => "this port is in another subnet now: not joined".to_string(),
        LeadWhy::OneNetwork => "both ports are in one network: not joined".to_string(),
        LeadWhy::OtherDomain(domain) => {
            format!("its clocks are in PTP domain {domain}: make the two the same")
        }
        LeadWhy::NoCable => "no cable".to_string(),
        LeadWhy::Listening => "looking for clocks and devices".to_string(),
        LeadWhy::HomeHasNoTime => "waiting for the first network's clock".to_string(),
        LeadWhy::NotProven => {
            "waiting until the first network's clock has been locked for 16 s".to_string()
        }
        LeadWhy::HomesTime => match status.announces {
            Some(a) if a.clock_accuracy <= 0x29 => {
                "gets the first network's time, within 1 ms".to_string()
            }
            Some(a) if a.clock_accuracy <= 0x2b => {
                "gets the first network's time, within 10 ms".to_string()
            }
            _ => "gets the first network's time, how exactly is not known".to_string(),
        },
        LeadWhy::OwnTime => "gets this computer's time".to_string(),
        LeadWhy::HomeLost => {
            "the first network's clock is lost, and this computer keeps time for the other"
                .to_string()
        }
        LeadWhy::HomeJumped(ns) if status.state == LeadState::Waiting => format!(
            "waiting: the first network's clock jumped by {}, and the other networks go first",
            apart(ns)
        ),
        LeadWhy::HomeJumped(ns) => format!(
            "the first network's clock jumped by {}, and the other has the old time still",
            apart(ns)
        ),
        LeadWhy::StepHeld => {
            "this computer did not follow a jump of the first network's clock".to_string()
        }
        LeadWhy::HomeNotKnown => "the first network's clock is none that was known".to_string(),
        LeadWhy::Circle => {
            "the time ran in a circle, and this computer stopped passing it on".to_string()
        }
        LeadWhy::BetterClock(port) => format!("another clock leads it: {}", port.clock),
        LeadWhy::SameClock(port) => format!(
            "it has the same grandmaster's time already, from {}",
            port.clock
        ),
        LeadWhy::FalseName(port) => format!(
            "{} gives another time in the name of the first network's clock",
            port.clock
        ),
        LeadWhy::Asked(_) => "not joined until you have answered".to_string(),
        _ => "in a state this version does not name".to_string(),
    }
}

/// `networks`: those that ask it, `one` when only one is led at all.
fn question_words(question: Question, networks: &[Ipv4Addr], one: bool) -> String {
    let named = || {
        let names: Vec<String> = networks.iter().map(Ipv4Addr::to_string).collect();
        names.join(", ")
    };
    let words = match question {
        Question::HomeWouldLose(port) => format!(
            "The clock {} would win: make the first network's the preferred one. Join all the \
             same?",
            port.clock
        ),
        Question::Jump(jump) => {
            let doubt = match jump.doubt {
                None => "",
                Some(JumpDoubt::Worse) => "The first network's clock came back worse than it was. ",
                Some(JumpDoubt::Again) => {
                    "The first network's clock jumped three times within 10 minutes. "
                }
                Some(_) => "The first network's clock is in doubt. ",
            };
            let whose = match one {
                true => "The other network's time".to_string(),
                false => format!("The time at {}", named()),
            };
            return match jump.ns {
                Some(ns) => format!(
                    "{doubt}{whose} would jump by {}, and what plays there may stop for a \
                     moment. Go on?",
                    apart(ns)
                ),
                None => format!(
                    "{doubt}{whose} may jump, by how much is not known, and what plays there \
                     may stop for a moment. Go on?"
                ),
            };
        }
        Question::OtherNotKnown => {
            "Nothing known was heard: is this still the other network?".to_string()
        }
        Question::HomeNotKnown => "Is this still the first network?".to_string(),
        Question::PassesTimeOn(port) => format!(
            "It gets its time through {}: give it the first network's instead?",
            port.clock
        ),
        Question::NameTaken => {
            "Another device there uses this clock's name: look again?".to_string()
        }
        _ => "Go on?".to_string(),
    };
    match one || question == Question::HomeNotKnown {
        true => words,
        false => format!("{}: {words}", named()),
    }
}

fn also_words(status: &LeadStatus) -> Option<String> {
    if let Some(port) = status.claims {
        return Some(format!(
            "  something there claims to be a better clock but gives no time: {}",
            port.clock
        ));
    }
    status
        .also_gives
        .map(|port| format!("  {} gives time there too: ours is the better", port.clock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_apart_is_said_in_the_unit_that_suits_it() {
        let said = [400, 850_000, -36_000_000, 3_200_000_000].map(apart);
        assert_eq!(said, ["0.4 µs", "850.0 µs", "36.0 ms", "3.2 s"]);
    }

    const A: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 5);
    const B: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 5);

    #[test]
    fn a_yes_is_to_the_question_that_was_printed() {
        let known = |ports| vec![question(Question::OtherNotKnown, ports)];
        let giving = [(A, 2, LeadState::Giving)];
        let yes = answer_to("yes", &known(vec![2]), &giving);
        assert_eq!(yes, Ok((Answer::Yes(Question::OtherNotKnown), vec![2])));
        assert!(answer_to("yes", &[], &giving).is_err());
        let off = answer_to("yes", &[], &[(A, 2, LeadState::Off)]);
        assert_eq!(off, Ok((Answer::Join, vec![2])));
        let no = Ok((Answer::NotNow, vec![2]));
        assert_eq!(answer_to("no", &known(vec![2]), &giving), no);
        assert_eq!(answer_to("no", &[], &giving), no);
        assert!(answer_to("y", &known(vec![2]), &giving).is_err());
    }

    /// Only this crate's library makes one, so it is changed from an empty one.
    fn question(question: Question, ports: Vec<u16>) -> LeadQuestion {
        LeadQuestion::new(question, ports)
    }

    #[test]
    fn with_several_networks_a_yes_names_the_one_it_is_for_if_that_is_not_clear() {
        let ports = [(A, 2, LeadState::Holding), (B, 3, LeadState::Asking)];
        // One question of both: one yes, to the first of its ports; a no to each.
        let home = [question(Question::HomeNotKnown, vec![2, 3])];
        let yes = Ok((Answer::Yes(Question::HomeNotKnown), vec![2]));
        assert_eq!(answer_to("yes", &home, &ports), yes);
        assert_eq!(answer_to("yes 198.51.100.5", &home, &ports), yes);
        let no = answer_to("no", &home, &ports);
        assert_eq!(no, Ok((Answer::NotNow, vec![2, 3])));
        // Two questions.
        let two = [
            question(Question::HomeNotKnown, vec![2]),
            question(Question::OtherNotKnown, vec![3]),
        ];
        assert!(answer_to("yes", &two, &ports).is_err());
        let there = answer_to("yes 198.51.100.5", &two, &ports);
        assert_eq!(there, Ok((Answer::Yes(Question::OtherNotKnown), vec![3])));
        assert!(answer_to("yes 203.0.113.9", &two, &ports).is_err());
        assert!(answer_to("yes 198.51.100.5 now", &two, &ports).is_err());
        assert!(answer_to("yes", &[], &ports).is_err());
        let off = [(A, 2, LeadState::Off), (B, 3, LeadState::Giving)];
        let join = answer_to("yes 192.0.2.5", &[], &off);
        assert_eq!(join, Ok((Answer::Join, vec![2])));
        assert!(answer_to("yes 198.51.100.5", &[], &off).is_err());
    }

    #[test]
    fn a_question_names_its_networks_only_where_there_are_several() {
        let one = question_words(Question::OtherNotKnown, &[A], true);
        assert!(!one.contains("192.0.2.5"), "{one}");
        let several = question_words(Question::OtherNotKnown, &[A], false);
        assert!(several.starts_with("192.0.2.5: "), "{several}");
        let home = question_words(Question::HomeNotKnown, &[A, B], false);
        assert_eq!(home, "Is this still the first network?");
    }

    #[test]
    fn a_network_without_a_clock_is_said() {
        assert!(verdict(None, None).starts_with("The first network has no clock"));
    }
}
