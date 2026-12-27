// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One clock for two networks this computer stands in. `anyway ptp-look`
//! says who gives the time in each, and what would happen if the first's were
//! given to the other; it only listens. `anyway ptp --lead-on` gives it.

use std::io::BufRead;
use std::net::Ipv4Addr;
use std::sync::mpsc;
use std::time::Duration;

use anyway_stream::foot::{Foot, LINUX_SO_FAR};
use anyway_stream::leading_port::{
    Answer, ComesBack, LeadConfig, LeadRefusal, LeadStatus, LeadWhy, Question,
};
use anyway_stream::net::LinkKind;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_look::{LeaderSeen, PtpLook, Winner};
use anyway_stream::ptp_service::{LeadingPort, PtpService};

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

/// What `anyway ptp` is asked to give the other network.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LeadOn {
    pub(crate) address: Ipv4Addr,
    pub(crate) ask: bool,
    pub(crate) path_trace: bool,
    pub(crate) step_rule: bool,
}

/// The time given to a second network beside `anyway ptp`, and what is said of
/// it.
pub(crate) struct Joined {
    port: LeadingPort,
    cursor: u64,
    asked: Option<Question>,
    also: Option<String>,
    answers: mpsc::Receiver<String>,
}

impl Joined {
    pub(crate) fn start(service: &PtpService, home: Ipv4Addr, lead: LeadOn) -> Result<Joined> {
        if !cfg!(target_os = "linux") {
            return Err(LINUX_SO_FAR.into());
        }
        let [_, foot] = feet(home, lead.address)?;
        let mut config = LeadConfig::default();
        if lead.ask {
            config.comes_back = ComesBack::Ask;
        }
        config.path_trace = lead.path_trace;
        if !lead.step_rule {
            config.step_limit = None;
        }
        let port = service.lead_on(&foot, config)?;
        let (said, answers) = mpsc::channel();
        // It ends with the program: a read of the terminal cannot be cut short.
        std::thread::Builder::new()
            .name("answers".into())
            .spawn(move || {
                for line in std::io::stdin().lock().lines().map_while(|line| line.ok()) {
                    if said.send(line).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Joined {
            port,
            cursor: 0,
            asked: None,
            also: None,
            answers,
        })
    }

    /// What is new, as lines; takes the answers typed since.
    pub(crate) fn lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        let status = self.port.status();
        for change in self.port.changes(&mut self.cursor) {
            lines.push(format!("other network: {}", why_words(change.why, &status)));
        }
        if self.asked.map(kind) != status.asks.map(kind) {
            if let Some(question) = status.asks {
                lines.push(format!("  {} (yes or no)", question_words(question)));
            }
        }
        self.asked = status.asks;
        let also = also_words(&status);
        if also != self.also {
            lines.extend(also.clone());
            self.also = also;
        }
        while let Ok(answer) = self.answers.try_recv() {
            let shown_ns = match self.asked {
                Some(Question::Jump(ns)) => Some(ns),
                _ => None,
            };
            match answer.trim() {
                "yes" => self.port.answer(Answer::Yes { shown_ns }),
                "no" => self.port.answer(Answer::NotNow),
                _ => lines.push("  the answers are yes and no".to_string()),
            }
        }
        lines
    }

    /// One line of `--measure`.
    pub(crate) fn measure_line(&self) -> String {
        let status = self.port.status();
        let some = |value: Option<String>| value.unwrap_or("-".to_string());
        let left = self.port.departure_stamps();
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
            self.port.from_elsewhere(),
            left.kernel,
            left.middle,
        )
    }
}

fn kind(question: Question) -> std::mem::Discriminant<Question> {
    std::mem::discriminant(&question)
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

fn question_words(question: Question) -> String {
    match question {
        Question::HomeWouldLose(port) => format!(
            "The clock {} would win: make the first network's the preferred one. Join all the \
             same?",
            port.clock
        ),
        Question::Jump(ns) => format!(
            "The other network's time would jump by {}, and what plays there may stop for a \
             moment. Go on?",
            apart(ns)
        ),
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

    #[test]
    fn a_network_without_a_clock_is_said() {
        assert!(verdict(None, None).starts_with("The first network has no clock"));
    }
}
