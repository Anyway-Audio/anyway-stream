// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp-look`: who gives the time in two networks this computer
//! stands in, and what would happen if the first's were given to the other.
//! It only listens.

use std::net::Ipv4Addr;
use std::time::Duration;

use anyway_stream::foot::{Foot, LINUX_SO_FAR};
use anyway_stream::net::LinkKind;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_look::{LeaderSeen, PtpLook, Winner};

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
