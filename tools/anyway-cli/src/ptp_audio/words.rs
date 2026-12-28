// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What `anyway ptp audio` says: each thing that stops it, with its sentence
//! and what to do next. The sentences stand here and nowhere else; nothing
//! compares them. How the clock itself stands is said by
//! [`anyway_stream::ptp_condition`].

use anyway_stream::phc_tools::nmea::civil_from_days;
use serde::{Deserialize, Serialize};

/// Why the card's clock cannot follow, or not now. The service writes it to a
/// file for `status`, so its names stay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub(super) enum Stop {
    /// No wired interface at all.
    NoWiredCard,
    SeveralCards {
        names: Vec<String>,
    },
    NoInterface {
        interface: String,
    },
    NoAddress {
        interface: String,
    },
    Wireless {
        interface: String,
    },
    NoClock {
        interface: String,
    },
    /// Its stamps cannot be had; why, as the clock itself says it.
    NoStamps {
        interface: String,
        detail: String,
    },
    /// The interface, or where its card sits, has a name that no rule can
    /// hold.
    OddName {
        name: String,
    },
    VirtualClocks {
        device: String,
    },
    SetsTheCard {
        program: String,
        pid: u32,
    },
    SetsTheComputer {
        program: String,
        pid: u32,
    },
    WillStart {
        unit: String,
    },
    ChronyTimeOfDay {
        file: String,
        line: usize,
    },
    ChronyStamps {
        file: String,
        line: usize,
    },
    /// The clock did not start; what the system said.
    NotStarted {
        detail: String,
    },
}

fn card(interface: &str) -> String {
    format!("The network card {interface}")
}

impl Stop {
    /// What is so.
    pub(super) fn text(&self) -> String {
        match self {
            Stop::NoWiredCard => "This computer has no wired network card.".into(),
            Stop::SeveralCards { names } => format!(
                "This computer has several wired network cards: {}.",
                names.join(", ")
            ),
            Stop::NoInterface { interface } => {
                format!("There is no network interface {interface}.")
            }
            Stop::NoAddress { interface } => {
                format!("The network interface {interface} has no IPv4 address.")
            }
            Stop::Wireless { interface } => format!(
                "{interface} is Wi-Fi. PTP does not work well enough over it, and its card has \
                 no clock for it."
            ),
            Stop::NoClock { interface } => format!(
                "{} has no clock of its own. PipeWire's AES67 and Inferno's card setting cannot \
                 use it.",
                card(interface)
            ),
            Stop::NoStamps { interface, detail } => format!(
                "{} cannot be used for this. Why: {detail}.",
                card(interface)
            ),
            Stop::OddName { name } => format!(
                "The system calls this network card {name:?}, which cannot be written into a \
                 rule."
            ),
            Stop::VirtualClocks { device } => format!(
                "Virtual clocks run on the card's clock {device}. While they do, the system lets \
                 nobody set it."
            ),
            Stop::SetsTheCard { program, pid } => format!(
                "{program} runs here (process {pid}), and may set the card's clock. Two programs \
                 on one clock work against each other."
            ),
            Stop::SetsTheComputer { program, pid } => format!(
                "{program} runs here (process {pid}). It would set this computer's time of day \
                 from the audio leader, whose date may be wrong."
            ),
            Stop::WillStart { unit } => format!(
                "The service {unit} starts with this computer, and may set the card's clock."
            ),
            Stop::ChronyTimeOfDay { file, line } => format!(
                "chrony is set to take the time of day from this card's clock: {file}, line \
                 {line} (refclock). It would then follow the audio leader, whose date may be \
                 wrong."
            ),
            Stop::ChronyStamps { file, line } => format!(
                "chrony is set to use this card's clock for its stamps: {file}, line {line} \
                 (hwtimestamp). It needs that clock to run free."
            ),
            Stop::NotStarted { detail } => {
                format!("The clock could not be started. Why: {detail}.")
            }
        }
    }

    /// What to do.
    pub(super) fn next(&self) -> String {
        match self {
            Stop::NoWiredCard | Stop::Wireless { .. } => {
                "Use a computer with a wired network card that has a clock (PTP).".into()
            }
            Stop::SeveralCards { names } => format!(
                "Say which one is in the audio network, for example: --interface {}",
                names.first().map_or("eth0", String::as_str)
            ),
            Stop::NoInterface { .. } => {
                "anyway interfaces lists those there are. A card that is plugged in later is \
                 found by itself."
                    .into()
            }
            Stop::NoAddress { .. } => {
                "Plug in the cable, or give it an address. It goes on by itself.".into()
            }
            Stop::NoClock { .. } => {
                "Anyway Route and anyway send --card work without one: use those.".into()
            }
            Stop::NoStamps { .. } => "anyway doctor says more about the card.".into(),
            Stop::OddName { .. } => "Please report it, with the output of anyway doctor.".into(),
            Stop::VirtualClocks { .. } => {
                "Switch them off, or leave this card to the program that made them.".into()
            }
            Stop::SetsTheCard { .. } | Stop::SetsTheComputer { .. } => {
                "Stop it, and keep it from starting with the computer. Or leave the card to it."
                    .into()
            }
            Stop::WillStart { unit } => {
                format!("If you do not need it: sudo systemctl disable --now {unit}")
            }
            Stop::ChronyTimeOfDay { .. } | Stop::ChronyStamps { .. } => {
                "Take that line out and start chrony again, or choose another card. Nothing of \
                 chrony was changed."
                    .into()
            }
            Stop::NotStarted { .. } => "It is tried again by itself.".into(),
        }
    }

    /// Both, as a trouble is written everywhere: `!` for what stops.
    pub(super) fn lines(&self) -> String {
        format!("! {}\n  {}", self.text(), self.next())
    }
}

/// Said first of all: many need none of this.
pub(super) const WHO_NEEDS_IT: &str = "This is for programs that read the network card's clock: \
     PipeWire's own AES67, and Inferno. Anyway Route, and anyway send and receive, do not need it.";

pub(super) const ROUTE_RUNS: &str =
    "- Anyway Route runs here. It needs none of this. Beside it the card's clock follows only \
     while another device in the network leads.";

/// How a leader's date reads. `tai_ns` since 1970.
pub(super) fn date(tai_ns: i64) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let (year, month, day) = civil_from_days(tai_ns.div_euclid(86_400_000_000_000));
    let month = usize::try_from(month - 1).ok().and_then(|m| MONTHS.get(m));
    format!("{day} {} {year}", month.unwrap_or(&"?"))
}

/// What PipeWire's file and Inferno need, to copy.
pub(super) fn to_copy(interface: &str, clock: &str, socket: &str) -> String {
    format!(
        "PipeWire: in its AES67 settings (pipewire-aes67.conf) set these two, and take out the \
         line sess.ts-refclk:\n    \
           clock.interface = \"{interface}\"\n    \
           ptp.management-socket = \"{socket}\"\n\
         Inferno:\n    \
           CLOCK_PATH={clock}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_of_each() -> Vec<Stop> {
        let interface = || "eth0".to_string();
        let program = || "ptp4l".to_string();
        let file = || "/etc/chrony.conf".to_string();
        let detail = || "no".to_string();
        vec![
            Stop::NoWiredCard,
            Stop::SeveralCards {
                names: vec!["eth0".into(), "eth1".into()],
            },
            Stop::NoInterface {
                interface: interface(),
            },
            Stop::NoAddress {
                interface: interface(),
            },
            Stop::Wireless {
                interface: interface(),
            },
            Stop::NoClock {
                interface: interface(),
            },
            Stop::NoStamps {
                interface: interface(),
                detail: detail(),
            },
            Stop::OddName { name: "a b".into() },
            Stop::VirtualClocks {
                device: "/dev/ptp0".into(),
            },
            Stop::SetsTheCard {
                program: program(),
                pid: 8,
            },
            Stop::SetsTheComputer {
                program: "phc2sys".into(),
                pid: 8,
            },
            Stop::WillStart {
                unit: "ptp4l.service".into(),
            },
            Stop::ChronyTimeOfDay {
                file: file(),
                line: 3,
            },
            Stop::ChronyStamps {
                file: file(),
                line: 3,
            },
            Stop::NotStarted { detail: detail() },
        ]
    }

    #[test]
    fn what_stops_is_said_with_what_to_do_and_is_written_and_read_whole() {
        for stop in one_of_each() {
            for text in [stop.text(), stop.next()] {
                assert!(!text.contains("  ") && !text.contains('\n'), "{text}");
                assert!(text.starts_with(char::is_alphanumeric), "{text}");
            }
            let written = toml::to_string(&stop).unwrap();
            assert_eq!(toml::from_str::<Stop>(&written).unwrap(), stop);
        }
    }

    #[test]
    fn a_date_reads_as_one() {
        assert_eq!(date(0), "1 January 1970");
        assert_eq!(date(2 * 86_400_000_000_000 + 5), "3 January 1970");
        assert_eq!(date(1_798_000_000_000_000_000), "23 December 2026");
    }
}
