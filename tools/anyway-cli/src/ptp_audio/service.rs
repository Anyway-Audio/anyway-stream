// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp audio run`, what the service runs: a follower that never
//! leads, on the network card's own stamps, and sets the card's clock by its
//! leader. It waits for whatever is missing, for ever: the card, its address,
//! another program that has the card. While it waits it says for what
//! ([`waits_for`]); once a clock runs, that says how it stands itself.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::proto::text::shown;
use anyway_stream::ptp_condition::Purpose;
use anyway_stream::ptp_service::{HardwareTimestamps, PtpConfig, PtpService};
use anyway_stream::timestamping::check;

use super::look;
use super::socket::Socket;
use super::systemd::Systemd;
use super::words::Stop;
use crate::ptp_status::Reporter;
use crate::{stopped, PtpNarration, Result};

/// The name its clock goes by in `anyway ptp status`.
pub(super) const PROGRAM: &str = "ptp audio";
/// Its folders in `/run`, which systemd makes and removes: the state, for
/// `anyway ptp status`, and the socket.
pub(super) const STATE_FOLDER: &str = "anyway/ptp-audio";
pub(super) const SOCKET_FOLDER: &str = "anyway-ptp-audio";
/// Where PipeWire asks whom the clock follows.
pub(super) const SOCKET: &str = "/run/anyway-ptp-audio/management";
/// What it waits for, while it waits.
const WAITS: &str = "/run/anyway/ptp-audio/waits.toml";

const LOOK: Duration = Duration::from_millis(250);
/// How often the interface is looked at, and whether the socket answers.
const CARD_LOOK: Duration = Duration::from_secs(1);
const ALIVE: Duration = Duration::from_secs(5);
/// How often other programs and chrony's settings are looked for.
const WAY_LOOK: Duration = Duration::from_secs(10);
/// How long the interface must stand another way before the clock is started
/// anew: an address is taken away and given again in a moment.
const MOVED: Duration = Duration::from_secs(2);

/// What the service waits for now, if it runs and waits.
pub(super) fn waits_for() -> Option<Stop> {
    let text = std::fs::read_to_string(WAITS).ok()?;
    toml::from_str(&text).ok()
}

/// The file of [`waits_for`].
struct Waits {
    file: PathBuf,
    now: Option<Stop>,
}

impl Waits {
    /// Says what is waited for, when that changes: in the journal, to
    /// systemd and in the file.
    fn say(&mut self, systemd: &Systemd, stop: Option<Stop>) {
        if self.now == stop {
            return;
        }
        match &stop {
            Some(stop) => {
                let line = format!("Waiting. {}", shown(&stop.text()));
                println!("{line}");
                systemd.does(&line);
                let text = toml::to_string(stop).unwrap_or_default();
                let new = self.file.with_extension("new");
                let written = std::fs::write(&new, text);
                let _ = written.and_then(|()| std::fs::rename(&new, &self.file));
            }
            None => {
                let _ = std::fs::remove_file(&self.file);
            }
        }
        self.now = stop;
    }
}

impl Drop for Waits {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Where the clock runs: when any of it changes, it is started anew.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    index: u32,
    address: Ipv4Addr,
    clock: u32,
}

/// Where a clock on `interface` would run now, or why it cannot. Asked every
/// second: it looks at nothing else.
fn place(interface: &str) -> std::result::Result<Place, Stop> {
    let gone = || Stop::NoInterface {
        interface: interface.into(),
    };
    let index = std::fs::read_to_string(format!("/sys/class/net/{interface}/ifindex"));
    let index = index.ok().and_then(|text| text.trim().parse().ok());
    Ok(Place {
        index: index.ok_or_else(gone)?,
        address: look::address(interface).ok_or_else(|| Stop::NoAddress {
            interface: interface.into(),
        })?,
        clock: check::clock_of(interface).ok_or_else(|| Stop::NoClock {
            interface: interface.into(),
        })?,
    })
}

/// Whether the clock at `was` has to be started anew, by where one would run
/// `now`. An address that is only away is not another one: the clock finds
/// itself again when it is back.
fn has_moved(was: &Place, now: &std::result::Result<Place, Stop>) -> bool {
    match now {
        Ok(now) => now != was,
        Err(Stop::NoAddress { .. }) => false,
        Err(_) => true,
    }
}

/// Follows on `interface` in `domain` until the program is told to end.
pub(super) fn run(interface: &str, domain: u8) -> Result<i32> {
    let systemd = Systemd::from_env();
    // Without systemd, as by hand for a trial, beside the state file.
    let folder = std::env::var_os("RUNTIME_DIRECTORY").map_or_else(
        || std::env::temp_dir().join(format!("anyway-ptp-audio-{}", std::process::id())),
        |_| PathBuf::from("/run").join(SOCKET_FOLDER),
    );
    if std::env::var_os("RUNTIME_DIRECTORY").is_none() {
        std::fs::create_dir_all(&folder)?;
    }
    let mut socket = Socket::open(&folder.join("management"))?;
    let mut waits = Waits {
        file: match std::env::var_os("RUNTIME_DIRECTORY") {
            Some(_) => WAITS.into(),
            None => folder.join("waits.toml"),
        },
        now: None,
    };
    println!(
        "Anyway {}: the clock of {} follows the leader in PTP domain {domain}. This computer's \
         time of day is not touched.",
        env!("CARGO_PKG_VERSION"),
        shown(interface)
    );
    println!(
        "Programs here ask whom it follows at {}",
        folder.join("management").display()
    );
    // Ready is when it runs and answers, not when it follows: a computer
    // without a leader still has to start.
    systemd.ready();
    let mut alive = Alive::new();
    while !stopped() {
        alive.look(&systemd, &mut socket);
        match start(interface, domain, &socket) {
            Ok((clock, card, place)) => {
                waits.say(&systemd, None);
                follow(&clock, &card, &place, &systemd, &mut socket, &mut alive);
                socket.set_clock(None);
            }
            Err(stop) => {
                waits.say(&systemd, Some(stop));
                let next = Instant::now() + CARD_LOOK;
                while Instant::now() < next && !stopped() {
                    std::thread::sleep(LOOK);
                }
            }
        }
    }
    systemd.ends();
    drop(socket);
    if std::env::var_os("RUNTIME_DIRECTORY").is_none() {
        drop(waits);
        let _ = std::fs::remove_dir(&folder);
    }
    Ok(0)
}

/// Tells systemd that this program is alive, as long as the socket answers.
struct Alive {
    next: Instant,
}

impl Alive {
    fn new() -> Alive {
        Alive {
            next: Instant::now(),
        }
    }

    fn look(&mut self, systemd: &Systemd, socket: &mut Socket) {
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + ALIVE;
        // Not answered: somebody uses up its room. Opened anew it has room
        // again; if that does not help either, systemd starts all anew.
        if socket.answers() || (socket.again().is_ok() && socket.answers()) {
            systemd.alive();
        }
    }
}

fn start(
    interface: &str,
    domain: u8,
    socket: &Socket,
) -> std::result::Result<(Arc<PtpService>, look::Card, Place), Stop> {
    let card = look::card(interface)?;
    let place = place(interface)?;
    let way = look::in_the_way(&card, true);
    if let Some(stop) = strangers(way) {
        return Err(stop);
    }
    let mut config = PtpConfig::follow(domain);
    config.identity = Some(socket.identity());
    config.hardware_timestamps = HardwareTimestamps::Required;
    config.steer_card_clock = true;
    let clock =
        PtpService::start_with(place.address, config).map_err(|error| Stop::NotStarted {
            detail: error.to_string(),
        })?;
    Ok((Arc::new(clock), card, place))
}

fn strangers(way: look::InTheWay) -> Option<Stop> {
    way.stops.into_iter().next()
}

/// Lets the card's clock follow, until the program ends, the card is
/// another, or somebody else has it.
fn follow(
    clock: &Arc<PtpService>,
    card: &look::Card,
    place_then: &Place,
    systemd: &Systemd,
    socket: &mut Socket,
    alive: &mut Alive,
) {
    let reporter = Reporter::start(PROGRAM, Purpose::Audio, clock);
    socket.set_clock(Some(clock.clone()));
    let (mut cursor, mut said) = (0, PtpNarration::default());
    let mut steps = 0;
    let (mut card_look, mut way_look) = (Instant::now(), Instant::now() + WAY_LOOK);
    let mut moved_since: Option<Instant> = None;
    println!(
        "PTP on {} ({}), {}",
        shown(&card.interface),
        place_then.address,
        card.device()
    );
    systemd.does("Listening for a leader.");
    while !stopped() {
        std::thread::sleep(LOOK);
        alive.look(systemd, socket);
        for timed in clock.events(&mut cursor) {
            if let Some(line) = said.event(&timed.event, clock.link()) {
                println!("{line}");
            }
        }
        for line in reporter.lines() {
            println!("{line}");
            if !line.starts_with([' ', '-']) {
                systemd.does(&line);
            }
        }
        if let Some(now) = clock.hardware_status().filter(|now| now.steps != steps) {
            steps = now.steps;
            println!("{}", step_line(now.last_step_ns.unwrap_or(0)));
        }
        if Instant::now() >= card_look {
            card_look = Instant::now() + CARD_LOOK;
            if !has_moved(place_then, &place(&card.interface)) {
                moved_since = None;
            } else if moved_since.get_or_insert_with(Instant::now).elapsed() >= MOVED {
                println!("The network card or its address is another one now. Starting anew.");
                return;
            }
        }
        if Instant::now() >= way_look {
            way_look = Instant::now() + WAY_LOOK;
            if let Some(stop) = strangers(look::in_the_way(card, true)) {
                println!("{}", shown(&stop.text()));
                println!("The card's clock is left alone while that is so.");
                return;
            }
        }
    }
}

/// One step of the card's clock, which programs that run on it may hear.
fn step_line(by_ns: i64) -> String {
    format!(
        "The network card's clock was set by {} in one step. Sound that runs on it may break.",
        crate::signed_time(by_ns)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_is_started_anew_for_another_card_or_address_and_not_for_a_cable() {
        let was = Place {
            index: 2,
            address: [192, 0, 2, 1].into(),
            clock: 0,
        };
        let other = |change: &dyn Fn(&mut Place)| {
            let mut now = was.clone();
            change(&mut now);
            Ok(now)
        };
        let interface = || "eth0".to_string();
        assert!(!has_moved(&was, &Ok(was.clone())));
        assert!(has_moved(&was, &other(&|p| p.index = 3)));
        assert!(has_moved(&was, &other(&|p| p.clock = 1)));
        let new: Ipv4Addr = [192, 0, 2, 9].into();
        assert!(has_moved(&was, &other(&|p| p.address = new)));
        let away = Stop::NoAddress {
            interface: interface(),
        };
        assert!(!has_moved(&was, &Err(away)));
        let gone = Stop::NoInterface {
            interface: interface(),
        };
        assert!(has_moved(&was, &Err(gone)));
    }

    #[test]
    fn a_step_says_how_far() {
        let line = step_line(3_200_000);
        assert!(line.contains("3.2"), "{line}");
    }
}
