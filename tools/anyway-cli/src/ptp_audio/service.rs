// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp audio run`, what the service runs: a follower that never
//! leads, on the network card's own stamps, and sets the card's clock by its
//! leader. It waits for whatever is missing, for ever: the card, its address,
//! another program that has the card. While it waits it says for what
//! ([`waits_for`]); once a clock runs, that says how it stands itself.

use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::proto::text::shown;
use anyway_stream::ptp_condition::Purpose;
use anyway_stream::ptp_service::{CardStep, HardwareTimestamps, PtpConfig, PtpService};
use anyway_stream::timestamping::check;

use super::careful;
use super::look;
use super::socket::{Asked, Socket};
use super::systemd::Systemd;
use super::words::{self, Stop};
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
pub(super) const ALIVE: Duration = Duration::from_secs(5);
/// How often other programs and chrony's settings are looked for.
const WAY_LOOK: Duration = Duration::from_secs(10);
/// How long the interface must stand another way before the clock is started
/// anew: an address is taken away and given again in a moment.
const MOVED: Duration = Duration::from_secs(2);

/// What the service waits for now, if it runs and waits.
pub(super) fn waits_for() -> Option<Stop> {
    let text = careful::said_by(std::path::Path::new(WAITS)).ok()?;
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
    fn say(&mut self, world: &impl World, systemd: &Systemd, stop: Option<Stop>) {
        if self.now == stop {
            return;
        }
        match &stop {
            Some(stop) => {
                let line = format!("Waiting. {}", shown(&stop.text()));
                world.say(&line);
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

/// What the service needs of the computer; tests have a pretended one.
trait World {
    type Clock: Runs;
    fn card(&self, interface: &str) -> std::result::Result<look::Card, Stop>;
    fn place(&self, interface: &str) -> std::result::Result<Place, Stop>;
    /// What is in the way of the card's clock, the first of it.
    fn stranger(&self, card: &look::Card) -> Option<Stop>;
    fn start(&self, at: Ipv4Addr, config: PtpConfig) -> std::result::Result<Self::Clock, Stop>;
    /// Whether the program is told to end.
    fn ended(&self) -> bool;
    fn now(&self) -> Instant;
    fn pause(&self, time: Duration);
    /// A line for the journal.
    fn say(&self, line: &str);
}

/// A clock that runs. It ends when it is dropped.
trait Runs {
    fn asked(&self) -> Arc<dyn Asked>;
    /// What there is to say since the last call, and whether it is what the
    /// service does now.
    fn news(&mut self) -> Vec<(String, bool)>;
}

/// This computer.
struct Here;

impl World for Here {
    type Clock = Following;

    fn card(&self, interface: &str) -> std::result::Result<look::Card, Stop> {
        look::card(interface)
    }

    fn place(&self, interface: &str) -> std::result::Result<Place, Stop> {
        place(interface)
    }

    fn stranger(&self, card: &look::Card) -> Option<Stop> {
        look::in_the_way(card, true).stops.into_iter().next()
    }

    fn start(&self, at: Ipv4Addr, config: PtpConfig) -> std::result::Result<Following, Stop> {
        let clock = PtpService::start_with(at, config).map_err(|error| Stop::NotStarted {
            detail: error.to_string(),
        })?;
        Ok(Following::new(Arc::new(clock)))
    }

    fn ended(&self) -> bool {
        stopped()
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&self, time: Duration) {
        std::thread::sleep(time);
    }

    fn say(&self, line: &str) {
        println!("{line}");
    }
}

/// The clock on the network, with what was said of it.
struct Following {
    clock: Arc<PtpService>,
    reporter: Reporter,
    cursor: u64,
    said: PtpNarration,
    /// The number of the last step told.
    steps: u64,
    odd: words::Dates,
}

impl Following {
    fn new(clock: Arc<PtpService>) -> Following {
        Following {
            reporter: Reporter::start(PROGRAM, Purpose::Audio, &clock),
            clock,
            cursor: 0,
            said: PtpNarration::default(),
            steps: 0,
            odd: words::Dates::default(),
        }
    }
}

impl Runs for Following {
    fn asked(&self) -> Arc<dyn Asked> {
        self.clock.clone()
    }

    fn news(&mut self) -> Vec<(String, bool)> {
        let clock = &self.clock;
        let mut news = Vec::new();
        for timed in clock.events(&mut self.cursor) {
            let line = self.said.event(&timed.event, clock.link());
            news.extend(line.map(|line| (line, false)));
        }
        for line in self.reporter.lines() {
            let does = !line.starts_with([' ', '-']);
            news.push((line, does));
        }
        let here = words::utc_here();
        for step in clock.card_steps(self.steps) {
            self.steps = step.number;
            news.push((step_line(step), false));
            let line = step.to_ns.and_then(|to| self.odd.line(to, here));
            news.extend(line.map(|line| (line, false)));
        }
        // It may have stood there already.
        let leaders = clock.clock().filter(|_| clock.holds_card_clock());
        let leaders = leaders.map(|clock| clock.ptp_ns(anyway_stream::net::local_now_ns()));
        let line = leaders.and_then(|now| self.odd.line(now, here));
        news.extend(line.map(|line| (line, false)));
        news
    }
}

/// A folder of the service's own, where systemd gave none: started by hand, as
/// for a trial. Never in `/tmp`, where anybody can put one with its name, or a
/// link in it, first.
fn own_folder() -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    let base = match root {
        true => Some(PathBuf::from("/run")),
        false => std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
    };
    let base = base.filter(|base| base.is_absolute()).ok_or_else(|| {
        io::Error::other("no folder in memory of this user's own (XDG_RUNTIME_DIR)")
    })?;
    let folder = base.join(format!("{SOCKET_FOLDER}-{}", std::process::id()));
    // One that is there already is refused, and so is a link.
    let made = std::fs::DirBuilder::new().mode(0o755).create(&folder);
    made.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", folder.display())))?;
    Ok(folder)
}

/// Follows on `interface` in `domain` until the program is told to end.
pub(super) fn run(interface: &str, domain: u8) -> Result<i32> {
    let systemd = Systemd::from_env();
    let folder = match std::env::var_os("RUNTIME_DIRECTORY") {
        Some(_) => PathBuf::from("/run").join(SOCKET_FOLDER),
        None => own_folder()?,
    };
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
    go_on(&Here, interface, domain, &systemd, &mut socket, &mut waits);
    systemd.ends();
    drop(socket);
    if std::env::var_os("RUNTIME_DIRECTORY").is_none() {
        drop(waits);
        let _ = std::fs::remove_dir(&folder);
    }
    Ok(0)
}

/// Follows whenever that can be, until the program is told to end.
fn go_on<W: World>(
    world: &W,
    interface: &str,
    domain: u8,
    systemd: &Systemd,
    socket: &mut Socket,
    waits: &mut Waits,
) {
    let mut alive = Alive::new(world.now());
    while !world.ended() {
        alive.look(world, systemd, socket);
        match start(world, interface, domain, socket) {
            Ok((mut clock, card, place)) => {
                waits.say(world, systemd, None);
                follow(
                    world, &mut clock, &card, &place, systemd, socket, &mut alive,
                );
                // Nobody is named any more before it ends.
                socket.set_clock(None);
            }
            Err(stop) => {
                waits.say(world, systemd, Some(stop));
                let next = world.now() + CARD_LOOK;
                while world.now() < next && !world.ended() {
                    world.pause(LOOK);
                }
            }
        }
    }
}

/// The socket, as far as [`Alive`] goes.
trait Answers {
    fn answers(&self) -> bool;
    fn again(&mut self) -> io::Result<()>;
}

impl Answers for Socket {
    fn answers(&self) -> bool {
        Socket::answers(self)
    }

    fn again(&mut self) -> io::Result<()> {
        Socket::again(self)
    }
}

/// Tells systemd that this program is alive, as long as the socket answers.
struct Alive {
    next: Instant,
}

impl Alive {
    fn new(now: Instant) -> Alive {
        Alive { next: now }
    }

    fn look(&mut self, world: &impl World, systemd: &Systemd, socket: &mut impl Answers) {
        if world.now() < self.next {
            return;
        }
        self.next = world.now() + ALIVE;
        // Not answered: somebody uses up its room. Opened anew it has room
        // again; if that does not help either, systemd starts all anew.
        if socket.answers() {
            systemd.alive();
            return;
        }
        world.say("Questions at the socket waited too long. It is opened anew.");
        if socket.again().is_ok() && socket.answers() {
            systemd.alive();
        }
    }
}

fn start<W: World>(
    world: &W,
    interface: &str,
    domain: u8,
    socket: &Socket,
) -> std::result::Result<(W::Clock, look::Card, Place), Stop> {
    let card = world.card(interface)?;
    let place = world.place(interface)?;
    if let Some(stop) = world.stranger(&card) {
        return Err(stop);
    }
    let mut config = PtpConfig::follow(domain);
    config.identity = Some(socket.identity());
    config.hardware_timestamps = HardwareTimestamps::Required;
    config.steer_card_clock = true;
    let clock = world.start(place.address, config)?;
    Ok((clock, card, place))
}

/// Lets the card's clock follow, until the program ends, the card is
/// another, or somebody else has it.
fn follow<W: World>(
    world: &W,
    clock: &mut W::Clock,
    card: &look::Card,
    place_then: &Place,
    systemd: &Systemd,
    socket: &mut Socket,
    alive: &mut Alive,
) {
    socket.set_clock(Some(clock.asked()));
    let (mut card_look, mut way_look) = (world.now(), world.now() + WAY_LOOK);
    let mut moved_since: Option<Instant> = None;
    world.say(&format!(
        "PTP on {} ({}), {}",
        shown(&card.interface),
        place_then.address,
        card.device()
    ));
    systemd.does("Listening for a leader.");
    while !world.ended() {
        world.pause(LOOK);
        alive.look(world, systemd, socket);
        for (line, does) in clock.news() {
            world.say(&line);
            if does {
                systemd.does(&line);
            }
        }
        let now = world.now();
        if now >= card_look {
            card_look = now + CARD_LOOK;
            if !has_moved(place_then, &world.place(&card.interface)) {
                moved_since = None;
            } else if now - *moved_since.get_or_insert(now) >= MOVED {
                world.say("The network card or its address is another one now. Starting anew.");
                return;
            }
        }
        if now >= way_look {
            way_look = now + WAY_LOOK;
            if let Some(stop) = world.stranger(card) {
                world.say(&shown(&stop.text()).to_string());
                world.say("The card's clock is left alone while that is so.");
                return;
            }
        }
    }
}

/// One step of the card's clock, which programs that run on it may hear.
fn step_line(step: CardStep) -> String {
    let to = step
        .to_ns
        .map_or(String::new(), |to| format!(", to {}", words::date(to)));
    format!(
        "The network card's clock was set by {} in one step{to}. Sound that runs on it may break.",
        crate::signed_time(step.by_ns)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::proto::ptp::ClockIdentity;
    use anyway_stream::timestamping::CardSetting;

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

    /// A pretended computer: its time goes on by the pauses, and a script says
    /// what stands in the way and when it ends.
    struct Pretended {
        begun: Instant,
        gone: std::cell::Cell<Duration>,
        ends: Duration,
        /// When another program runs.
        stranger: std::ops::Range<Duration>,
        /// Each clock started, and when.
        starts: std::cell::RefCell<Vec<(Duration, PtpConfig)>>,
        said: std::cell::RefCell<Vec<String>>,
        /// Asked at every pause, with the time.
        at_pause: Box<dyn Fn(Duration)>,
    }

    fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    impl Pretended {
        fn new(ends: u64, stranger: std::ops::Range<u64>, at_pause: Box<dyn Fn(Duration)>) -> Self {
            Pretended {
                begun: Instant::now(),
                gone: Default::default(),
                ends: s(ends),
                stranger: s(stranger.start)..s(stranger.end),
                starts: Default::default(),
                said: Default::default(),
                at_pause,
            }
        }
    }

    /// A clock that names a leader for as long as it is asked.
    struct Leads;

    const OWN: ClockIdentity = ClockIdentity([2, 0, 0, 0, 0, 0, 0, 1]);

    impl Asked for Leads {
        fn identity(&self) -> ClockIdentity {
            OWN
        }

        fn answer(&self, _question: &[u8]) -> Option<Vec<u8>> {
            Some(b"the leader".to_vec())
        }
    }

    struct Clock;

    impl Runs for Clock {
        fn asked(&self) -> Arc<dyn Asked> {
            Arc::new(Leads)
        }

        fn news(&mut self) -> Vec<(String, bool)> {
            Vec::new()
        }
    }

    impl World for Pretended {
        type Clock = Clock;

        fn card(&self, interface: &str) -> std::result::Result<look::Card, Stop> {
            Ok(look::Card {
                interface: interface.into(),
                clock: 0,
                place: "0000:01:00.0".into(),
                shared_with: Vec::new(),
                setting: CardSetting {
                    tx_type: 0,
                    rx_filter: 0,
                },
            })
        }

        fn place(&self, _interface: &str) -> std::result::Result<Place, Stop> {
            Ok(Place {
                index: 2,
                address: [192, 0, 2, 1].into(),
                clock: 0,
            })
        }

        fn stranger(&self, _card: &look::Card) -> Option<Stop> {
            let runs = self.stranger.contains(&self.gone.get());
            runs.then(|| Stop::SetsTheCard {
                program: "ptp4l".into(),
                pid: 7,
            })
        }

        fn start(&self, _at: Ipv4Addr, config: PtpConfig) -> std::result::Result<Clock, Stop> {
            self.starts.borrow_mut().push((self.gone.get(), config));
            Ok(Clock)
        }

        fn ended(&self) -> bool {
            self.gone.get() >= self.ends
        }

        fn now(&self) -> Instant {
            self.begun + self.gone.get()
        }

        fn pause(&self, time: Duration) {
            self.gone.set(self.gone.get() + time);
            (self.at_pause)(self.gone.get());
        }

        fn say(&self, line: &str) {
            self.said.borrow_mut().push(line.into());
        }
    }

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("anyway-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// While another program has the card, no clock runs, and nobody is told a
    /// leader's name; as soon as it has gone, one does.
    #[test]
    fn the_clock_runs_only_while_nobody_else_has_the_card() {
        let folder = folder("service");
        let path = folder.join("management");
        let mut socket = Socket::open(&path).unwrap();
        // Who is named, second by second.
        let named = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let asker = super::super::socket::tests::asker(&path);
        let at_pause = {
            let named = named.clone();
            move |now: Duration| {
                if now.subsec_millis() == 0 {
                    asker.send(&super::super::socket::question()).unwrap();
                    let mut buf = [0; 1500];
                    let n = asker.recv(&mut buf).unwrap();
                    named
                        .borrow_mut()
                        .push((now.as_secs(), &buf[..n] == b"the leader"));
                }
            }
        };
        let world = Pretended::new(60, 0..5, Box::new(at_pause));
        let mut waits = Waits {
            file: folder.join("waits.toml"),
            now: None,
        };
        let systemd = Systemd::from_env();
        go_on(&world, "eth0", 3, &systemd, &mut socket, &mut waits);
        let starts = world.starts.borrow();
        assert_eq!(starts.len(), 1);
        assert!((s(5)..=s(6)).contains(&starts[0].0), "{:?}", starts[0].0);
        // On the card's own stamps and no others; it sets the card's clock,
        // and it never leads.
        let config = &starts[0].1;
        assert_eq!(config.hardware_timestamps, HardwareTimestamps::Required);
        assert!(config.steer_card_clock);
        assert_eq!(config.domain, 3);
        assert_eq!(config.serve, anyway_stream::ptp_service::Serve::Never);
        assert!(config.identity.is_some());
        for (second, leader) in named.borrow_mut().drain(..) {
            assert_eq!(leader, second > 5, "{second}");
        }
        drop(starts);

        // One that comes later: noticed within the ten seconds.
        let world = Pretended {
            starts: Default::default(),
            stranger: s(12)..s(47),
            gone: Default::default(),
            ..world
        };
        go_on(&world, "eth0", 3, &systemd, &mut socket, &mut waits);
        let starts: Vec<Duration> = world.starts.borrow().iter().map(|start| start.0).collect();
        assert_eq!(starts.len(), 2, "{starts:?}");
        assert!((s(47)..=s(48)).contains(&starts[1]), "{starts:?}");
        for (second, leader) in named.borrow().iter() {
            if (21..=47).contains(second) {
                assert!(!leader, "{second}");
            }
        }
        let said = world.said.borrow().join("\n");
        assert!(
            said.contains("ptp4l") && said.contains("left alone"),
            "{said}"
        );
        drop(socket);
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// systemd is told that the service lives only when the socket answers,
    /// opened anew if need be.
    #[test]
    fn a_service_whose_socket_does_not_answer_is_not_called_alive() {
        struct Door {
            answers: bool,
            again_helps: bool,
            opened: u32,
        }
        impl Answers for Door {
            fn answers(&self) -> bool {
                self.answers
            }
            fn again(&mut self) -> io::Result<()> {
                self.opened += 1;
                self.answers |= self.again_helps;
                Ok(())
            }
        }
        let folder = folder("alive");
        let path = folder.join("notify");
        let theirs = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        theirs.set_nonblocking(true).unwrap();
        let systemd = Systemd::at(Some(path.as_os_str()));
        let told = || theirs.recv(&mut [0; 64]).is_ok();
        for (answers, again_helps, opened, alive) in [
            (true, false, 0, true),
            (false, true, 1, true),
            (false, false, 1, false),
        ] {
            let world = Pretended::new(60, 0..0, Box::new(|_| {}));
            let mut door = Door {
                answers,
                again_helps,
                opened: 0,
            };
            let mut look = Alive::new(world.now());
            look.look(&world, &systemd, &mut door);
            assert_eq!((told(), door.opened), (alive, opened));
            // Not at every turn.
            world.pause(ALIVE / 2);
            look.look(&world, &systemd, &mut door);
            assert!(!told());
            world.pause(ALIVE / 2);
            look.look(&world, &systemd, &mut door);
            assert_eq!(told(), alive);
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_step_says_how_far_and_where_to() {
        let line = step_line(anyway_stream::ptp_service::CardStep::for_test(
            3_200_000,
            Some(2 * 86_400_000_000_000),
        ));
        assert!(
            line.contains("3.2") && line.contains("3 January 1970"),
            "{line}"
        );
    }
}
