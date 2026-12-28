// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A [`LeadingPort`]: the rules of [`crate::leading_port`] on real sockets,
//! beside a [`PtpService`] that follows home's clock.
//!
//! Its sockets are held to its own interface, so nothing heard there comes
//! to the clock at home, and it reads that clock and never writes to it. Its
//! messages are stamped in software.
//!
//! **Several of them.** Each has its sockets, its two threads and its rules'
//! state. In common they have what is decided once ([`Core`]), what is known of
//! home's interface, and one thread that lists the computer's interfaces
//! ([`Leads::watch`]). A port waits for none of the others: it sends without
//! waiting and holds no common lock then, and what the watching thread found
//! last may be old, but is never waited for.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, TryLockError, Weak};
use std::time::Duration;

use super::{
    drain_queued, recover, reply_to, to_unicast, until_next_pass, Arrivals, Heard, PtpService,
    Shared,
};
use crate::foot::{Foot, FootState, LINUX_SO_FAR};
use crate::leading_port::{
    Answer, BothSeen, Core, HomeWord, Lead, LeadChange, LeadConfig, LeadRefusal, LeadState,
    LeadStatus, Question, FIRST_PORT,
};
use crate::net::{self, local_now_ns, LinkKind};
use crate::ordinary_clock::{mix, Port, Sent, Transmit};
use crate::proto::ptp::{self, PortIdentity};
use crate::ptp_neighbour::Neighbour;
use crate::timestamping::departures::{Departure, Departures};
use crate::timestamping::DepartureStamps;

/// How often the interfaces are listed again.
const LISTED: Duration = Duration::from_secs(1);
/// The most networks one clock leads: until the load of more was measured on
/// a small computer.
const MOST_PORTS: usize = 8;
/// How often it is asked how many times a cable was found.
const CABLES_NS: i64 = 50_000_000;
/// How soon the socket for unicast is tried again when it could not be opened.
const ASKED_AGAIN_NS: i64 = 1_000_000_000;

/// The sockets on one interface: opened again when that is made again. They
/// hear the group alone, and take no unicast from another program.
struct Sockets {
    foot: Foot,
    event: UdpSocket,
    general: UdpSocket,
    departures: Departures,
    /// The one that is asked by unicast: only while the port gives time.
    asked: Mutex<Option<Arc<Asked>>>,
}

struct Asked {
    socket: UdpSocket,
    /// Listed as one of this program's, so that home's service does not take
    /// it for another program's.
    _ours: Option<Neighbour>,
}

impl Sockets {
    fn open(foot: &Foot) -> io::Result<Sockets> {
        let open = |port| {
            let socket = foot
                .open(ptp::MULTICAST, port)
                .map_err(|error| super::port_error(error, port))?;
            foot.send_from(&socket, net::DSCP_CLOCK)?;
            Ok::<_, io::Error>(socket)
        };
        let event = open(ptp::EVENT_PORT)?;
        let departures = Departures::default();
        departures.ask(&event);
        Ok(Sockets {
            foot: foot.clone(),
            general: open(ptp::GENERAL_PORT)?,
            event,
            departures,
            asked: Mutex::new(None),
        })
    }

    fn asked(&self) -> Option<Arc<Asked>> {
        recover(&self.asked).clone()
    }

    /// Opens the socket for unicast, or closes it. Whether it is as wanted.
    fn be_asked(&self, wanted: bool) -> bool {
        let mut asked = recover(&self.asked);
        if asked.is_some() != wanted {
            let open = || self.foot.open_unicast(ptp::EVENT_PORT).ok();
            *asked = wanted.then(open).flatten().map(|socket| {
                Arc::new(Asked {
                    _ours: Neighbour::of(&socket),
                    socket,
                })
            });
        }
        asked.is_some() == wanted
    }

    /// Sends a message to the group. For an event message, when it left.
    fn send(&self, port: Port, bytes: &[u8]) -> Option<i64> {
        let to = |port| SocketAddrV4::new(ptp::MULTICAST, port);
        if port == Port::General {
            let _ = Foot::send_now(&self.general, bytes, to(ptp::GENERAL_PORT));
            return None;
        }
        let send = || Foot::send_now(&self.event, bytes, to(ptp::EVENT_PORT));
        let departure = self.departures.send(&self.event, send).ok()?;
        self.departures.note(departure);
        Some(match departure {
            Departure::Kernel(at) => at,
            Departure::Between(before, after) | Departure::Missed(before, after) => {
                before + (after - before) / 2
            }
        })
    }
}

/// What the listing of the interfaces said of a port's.
struct Found {
    /// The one with its address, unless there is none.
    foot: Option<Foot>,
    wireless: bool,
    /// Its interface has an address in another subnet now, and none in its own.
    other_address: bool,
}

/// Home's interface, as all the ports know it.
struct HomeFoot {
    look: Mutex<HomeLook>,
    /// Whether it has a cable, and times it was found again.
    cable: AtomicBool,
    returns: AtomicU64,
}

struct HomeLook {
    foot: Foot,
    /// Cables found so far, where the system counts them.
    cables: Option<u64>,
    cables_ns: i64,
}

impl HomeFoot {
    /// Reads its state, unless another port does so now.
    fn look(&self, now: i64) {
        let mut look = match self.look.try_lock() {
            Ok(look) => look,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let state = look.foot.state();
        let cable = !matches!(state, FootState::Down(_) | FootState::Absent);
        let mut again = u64::from(cable && !self.cable.load(Ordering::Relaxed));
        if now >= look.cables_ns {
            look.cables_ns = now + CABLES_NS;
            let cables = net::interface_link_ups(&look.foot.name);
            // Out and in again between two looks.
            again += u64::from(found_again(look.cables, cables));
            look.cables = cables;
        }
        self.returns.fetch_add(again, Ordering::Relaxed);
        self.cable.store(cable, Ordering::Relaxed);
    }
}

fn found_again(before: Option<u64>, now: Option<u64>) -> bool {
    before.zip(now).is_some_and(|(before, now)| now != before)
}

/// What the leading ports of one service have in common.
struct Common {
    core: Arc<Mutex<Core>>,
    near: HomeFoot,
    /// Counts home's words.
    words: AtomicU64,
    /// The watching thread ends with this.
    _watched: mpsc::Sender<()>,
}

/// The leading ports of a [`PtpService`].
#[derive(Default)]
pub(super) struct Leads(Mutex<Ports>);

#[derive(Default)]
struct Ports {
    /// There while there are ports.
    common: Option<Arc<Common>>,
    all: Vec<(u16, Arc<Leading>)>,
    /// The number each address was given: never another's while the service
    /// runs (IEEE 1588-2019 7.5.2.3).
    numbers: Vec<Ipv4Addr>,
}

impl Ports {
    fn number(&mut self, address: Ipv4Addr) -> u16 {
        let known = self.numbers.iter().position(|given| *given == address);
        let at = known.unwrap_or_else(|| {
            self.numbers.push(address);
            self.numbers.len() - 1
        });
        FIRST_PORT.saturating_add(at as u16)
    }

    /// Why no port can be added on `foot` with `config`.
    fn why_not(&self, foot: &Foot, config: &LeadConfig) -> Option<String> {
        let agrees = |common: &Arc<Common>| recover(&common.core).agrees(config);
        if !self.common.as_ref().is_none_or(agrees) {
            let why = "the networks this clock leads are led with one setting, and this is another";
            return Some(why.to_string());
        }
        if self.all.len() >= MOST_PORTS {
            return Some(format!(
                "this clock leads {MOST_PORTS} networks already, and more were not tried"
            ));
        }
        self.all.iter().find_map(|(_, port)| {
            let other = port.sockets().foot.clone();
            if other.index == foot.index {
                return Some(format!("{} leads a network already", foot.name));
            }
            other.same_subnet(foot).then(|| {
                format!(
                    "{} and {} are in one subnet: each network needs a different one",
                    other.address, foot.address
                )
            })
        })
    }
}

impl Leads {
    /// Lists the interfaces once a second, and leaves each port what it found.
    /// Nobody waits for it: a driver that holds the system's list up holds up
    /// this thread and nothing else.
    fn watch(leads: &Weak<Leads>, ended: &mpsc::Receiver<()>) {
        while ended.recv_timeout(LISTED) == Err(RecvTimeoutError::Timeout) {
            // Nothing is known when it fails: what was found before stands.
            let Ok(feet) = Foot::all() else { continue };
            let Some(leads) = leads.upgrade() else { return };
            let (common, ports) = {
                let ports = recover(&leads.0);
                (ports.common.clone(), ports.all.clone())
            };
            drop(leads);
            let at = |address| feet.iter().find(|foot| foot.address == address).cloned();
            if let Some(common) = common {
                let mut look = recover(&common.near.look);
                if let Some(home) = at(look.foot.address) {
                    look.foot = home;
                }
            }
            for (_, port) in ports {
                let was = port.sockets().foot.clone();
                let foot = was.among(&feet);
                let wireless = foot
                    .as_ref()
                    .is_some_and(|foot| foot.link_kind() == LinkKind::Wireless);
                *recover(&port.found) = Some(Found {
                    wireless,
                    other_address: feet.iter().any(|foot| foot.name == was.name),
                    foot,
                });
            }
        }
    }

    /// The last thing to do for a port: the clock at home is told when there
    /// is none any more, and not before.
    fn remove(&self, port: &Arc<Leading>) {
        let mut ports = recover(&self.0);
        ports.all.retain(|(_, other)| !Arc::ptr_eq(other, port));
        if ports.all.is_empty() && ports.common.take().is_some() {
            let Leading { home, .. } = &**port;
            home.with(|clock| clock.set_leads(None));
        }
    }
}

struct Leading {
    lead: Mutex<Lead>,
    home: Arc<Shared>,
    /// Set when home's service is dropped: nobody keeps its clock then.
    home_stopped: Arc<AtomicBool>,
    /// Times home's interface was found again ([`PtpService::interface_rejoins`]).
    rejoins: Arc<AtomicU64>,
    common: Arc<Common>,
    leads: Arc<Leads>,
    /// What was found of its interface since it was last asked.
    found: Mutex<Option<Found>>,
    sockets: Mutex<Arc<Sockets>>,
    stop: AtomicBool,
    /// Set by a sleep: what is queued from before it is thrown away.
    drain: AtomicBool,
    /// Messages not heard for where they came from.
    elsewhere: AtomicU64,
    /// Whether only senders on the interface's own subnets are heard.
    on_link_only: bool,
}

/// A further port of a [`PtpService`]'s clock, that gives the time of the
/// service's network to another one. Stops when dropped, and when the service
/// is. There may be up to 8, each in a network of its own: then all give one
/// time, and a question about a jump of home's time is one for all of them
/// ([`PtpService::leads`]).
///
/// It sends nothing until it has listened, home's clock has been locked for
/// 16 s, and no better clock is there; what it does then is in
/// [`crate::leading_port`].
pub struct LeadingPort {
    leading: Arc<Leading>,
}

/// Which of the two networks is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The one whose time is given.
    Home,
    /// The one it is given to.
    Other,
}

fn refused(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why.into())
}

impl PtpService {
    /// Gives the time of this service's network to the one `foot` stands in.
    /// The service goes on as it was, and nothing heard on `foot` reaches it.
    ///
    /// Fails with [`io::ErrorKind::Unsupported`] elsewhere than on Linux, and
    /// with [`io::ErrorKind::InvalidInput`] on Wi-Fi or a link of unknown
    /// kind, in this service's own subnet or on its interface, under the
    /// ST 2059-2 profile, for a service that follows or serves by address,
    /// in a network it leads already, for a ninth, and with a `config` that
    /// says something else than that of the ports there are, but for
    /// [`LeadConfig::seen`]: what is decided once for all has one setting.
    pub fn lead_on(&self, foot: &Foot, config: LeadConfig) -> io::Result<LeadingPort> {
        self.lead_on_link(foot, config, foot.link_kind())
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: as [`PtpService::lead_on`], the link of `foot` taken to be
    /// wired.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn lead_on_for_test(&self, foot: &Foot, config: LeadConfig) -> io::Result<LeadingPort> {
        self.lead_on_link(foot, config, LinkKind::Wired)
    }

    fn lead_on_link(
        &self,
        foot: &Foot,
        config: LeadConfig,
        link: LinkKind,
    ) -> io::Result<LeadingPort> {
        if !cfg!(any(target_os = "linux", target_os = "android")) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, LINUX_SO_FAR));
        }
        match link {
            LinkKind::Wired => {}
            LinkKind::Wireless => {
                return Err(refused("Wi-Fi cannot pass the clock on: use a cable"))
            }
            _ => {
                let name = &foot.name;
                return Err(refused(format!(
                    "{name} is not known to be a wired network port: no clock is passed on there"
                )));
            }
        }
        let now = local_now_ns();
        let (word, home, minor_version, why) = self.clock.with(|clock| {
            let why = clock.why_it_cannot_lead();
            let (address, minor) = (clock.port_address(), clock.ptp_minor_version());
            (clock.home_word(now), address, minor, why)
        });
        if let Some(why) = why {
            return Err(refused(why));
        }
        let home = home.and_then(|address| Foot::at(address).ok());
        let home = home.ok_or_else(|| refused("the first network's interface is not there"))?;
        if home.index == foot.index || home.same_subnet(foot) {
            return Err(refused(format!(
                "{} and {} are in one network or subnet: the two need different ones",
                home.address, foot.address
            )));
        }
        // Not held while the sockets are opened, for which the system may have
        // to be waited for; so asked again, as another may have come meanwhile.
        if let Some(why) = recover(&self.leads.0).why_not(foot, &config) {
            return Err(refused(why));
        }
        let sockets = Sockets::open(foot)?;
        let mut ports = recover(&self.leads.0);
        if let Some(why) = ports.why_not(foot, &config) {
            return Err(refused(why));
        }
        let common = match &ports.common {
            Some(common) => common.clone(),
            None => {
                let common = self.lead_the_first(&config, word.identity, home)?;
                ports.common = Some(common.clone());
                common
            }
        };
        let number = ports.number(foot.address);
        let me = PortIdentity {
            clock: word.identity,
            port: number,
        };
        let seed = mix(now as u64 ^ u64::from_be_bytes(word.identity.0));
        let core = common.core.clone();
        let lead = Lead::new(core, config, self.domain, minor_version, me, seed, now);
        let leading = Arc::new(Leading {
            lead: Mutex::new(lead),
            home: self.clock.clone(),
            home_stopped: self.stop.clone(),
            rejoins: self.rejoins.clone(),
            common,
            leads: self.leads.clone(),
            found: Mutex::new(None),
            sockets: Mutex::new(Arc::new(sockets)),
            stop: AtomicBool::new(false),
            drain: AtomicBool::new(false),
            elsewhere: AtomicU64::new(0),
            on_link_only: self.on_link_only,
        });
        ports.all.push((number, leading.clone()));
        ports.all.sort_by_key(|(number, _)| *number);
        // Dropping it takes the ports' lock.
        drop(ports);
        let port = LeadingPort { leading };
        let (hears, sends) = (port.leading.clone(), port.leading.clone());
        std::thread::Builder::new()
            .name("ptp-lead-hear".into())
            .spawn(move || {
                crate::realtime::promote_current_thread(125_000_000, 100_000);
                hears.listen();
            })?;
        std::thread::Builder::new()
            .name("ptp-lead".into())
            .spawn(move || {
                // On time, so that a Sync leaves close to when it is stamped.
                crate::realtime::promote_current_thread(125_000_000, 100_000);
                sends.run();
            })?;
        Ok(port)
    }

    /// What the first leading port needs, and those after it share.
    fn lead_the_first(
        &self,
        config: &LeadConfig,
        me: ptp::ClockIdentity,
        home: Foot,
    ) -> io::Result<Arc<Common>> {
        let (watched, ended) = mpsc::channel();
        let leads = Arc::downgrade(&self.leads);
        std::thread::Builder::new()
            .name("ptp-lead-watch".into())
            .spawn(move || Leads::watch(&leads, &ended))?;
        let path_trace = config.path_trace;
        self.clock.with(|clock| clock.set_leads(Some(path_trace)));
        Ok(Arc::new(Common {
            core: Arc::new(Mutex::new(Core::new(config, me))),
            near: HomeFoot {
                look: Mutex::new(HomeLook {
                    foot: home,
                    cables: None,
                    cables_ns: 0,
                }),
                cable: AtomicBool::new(true),
                returns: AtomicU64::new(0),
            },
            words: AtomicU64::new(0),
            _watched: watched,
        }))
    }

    /// For tests: whether the clock at home still keeps the lists of clocks
    /// for ports that lead.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn keeps_paths_for_test(&self) -> bool {
        self.clock.with(|clock| clock.leads())
    }

    /// What all the networks this clock leads get now, and what is asked, each
    /// question once: empty while it leads none.
    pub fn leads(&self) -> LeadsStatus {
        let ports = recover(&self.leads.0).all.clone();
        let now = local_now_ns();
        let line = |(_, port): &(u16, Arc<Leading>)| {
            let mut status = recover(&port.lead).status(now);
            let holds = status.state == LeadState::Holding;
            let jump = matches!(status.asks, Some(Question::Jump(_)));
            if holds && jump && !recover(&port.common.core).asks_still() {
                status.asks = None;
            }
            LeadLine {
                foot: port.sockets().foot.clone(),
                status,
            }
        };
        let ports: Vec<LeadLine> = ports.iter().map(line).collect();
        let mut asked: Vec<LeadQuestion> = Vec::new();
        for line in &ports {
            let Some(question) = line.status.asks else {
                continue;
            };
            let number = line.status.port.port;
            match asked
                .iter_mut()
                .find(|asked| asked.question.is_one_with(&question))
            {
                Some(asked) => asked.ports.push(number),
                None => asked.push(LeadQuestion {
                    question,
                    ports: vec![number],
                }),
            }
        }
        LeadsStatus { ports, asked }
    }
}

/// What the networks led get: [`PtpService::leads`]. More fields may come.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct LeadsStatus {
    /// A line for each port, by its number.
    pub ports: Vec<LeadLine>,
    /// What a person is asked. A question about home's time is one for all the
    /// networks it is about: a yes at any one of its ports is one for all.
    pub asked: Vec<LeadQuestion>,
}

/// One leading port. More fields may come.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeadLine {
    /// Its interface.
    pub foot: Foot,
    /// What it does.
    pub status: LeadStatus,
}

/// One question. More fields may come.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeadQuestion {
    /// As the first of its ports has it.
    pub question: Question,
    /// The numbers of the ports that wait for the answer.
    pub ports: Vec<u16>,
}

impl LeadQuestion {
    /// One made by hand, as for a test of what is said of it.
    pub fn new(question: Question, ports: Vec<u16>) -> LeadQuestion {
        LeadQuestion { question, ports }
    }
}

impl LeadingPort {
    /// What it is doing and saying.
    pub fn status(&self) -> LeadStatus {
        recover(&self.leading.lead).status(local_now_ns())
    }

    /// Its changes of state since `*cursor`, oldest first, which moves
    /// `*cursor` past them; start a cursor at 0. The last 64 are kept.
    pub fn changes(&self, cursor: &mut u64) -> Vec<LeadChange> {
        recover(&self.leading.lead).changes(cursor)
    }

    /// Answers what it asks ([`LeadStatus::asks`]). Gives whether the answer
    /// counted: a yes does not to a question that is no longer asked, nor to
    /// a jump that is another one now, which is then asked about anew.
    pub fn answer(&self, answer: Answer) -> bool {
        recover(&self.leading.lead).answer(answer, local_now_ns())
    }

    /// Tells it that this is still the network it was: for a host that knows
    /// its devices by other names than PTP's.
    pub fn recognised(&self, side: Side) {
        recover(&self.leading.lead).recognised(side == Side::Home);
    }

    /// For tests: every send call of a Sync ends this much later, as in a
    /// driver that holds the sending thread.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn end_sends_late_for_test(&self, by_ns: i64) {
        let sockets = self.leading.sockets();
        sockets.departures.end_sends_late(by_ns);
    }

    /// What was seen of both networks, to be kept with the join and given to
    /// the next [`PtpService::lead_on`] ([`LeadConfig::seen`]).
    pub fn seen(&self) -> BothSeen {
        recover(&self.leading.lead).seen()
    }

    /// Ends the join: nothing is sent any more. PTP knows no goodbye, so
    /// the other network misses it after some seconds.
    pub fn end(&self) {
        recover(&self.leading.lead).end(local_now_ns());
    }

    /// The interface it is on, as last found.
    pub fn foot(&self) -> Foot {
        recover(&self.leading.sockets).foot.clone()
    }

    /// How the departures of its Syncs were stamped.
    pub fn departure_stamps(&self) -> DepartureStamps {
        recover(&self.leading.sockets).departures.status()
    }

    /// Messages it did not hear, as they came in by another interface, or the
    /// system did not say by which, or with
    /// [`super::PtpConfig::on_link_only`] from beyond the interface's subnets.
    pub fn from_elsewhere(&self) -> u64 {
        self.leading.elsewhere.load(Ordering::Relaxed)
    }
}

impl Drop for LeadingPort {
    fn drop(&mut self) {
        recover(&self.leading.lead).close(local_now_ns());
        self.leading.stop.store(true, Ordering::Relaxed);
        self.leading.leads.remove(&self.leading);
    }
}

/// What a port knows of its own interface.
#[derive(Default)]
struct Feet {
    /// Cables found so far, where the system counts them.
    cables: Option<u64>,
    cables_ns: i64,
    refused: Option<LeadRefusal>,
    /// The address is not on any interface.
    missing: bool,
}

impl Leading {
    fn sockets(&self) -> Arc<Sockets> {
        recover(&self.sockets).clone()
    }

    /// Home's word now, noticing a sleep first.
    fn word(&self, now: i64) -> HomeWord {
        let near = &self.common.near;
        // All of it in one go, and numbered: two ports that ask at one moment
        // may give their words to what they have in common in the other order.
        self.home.with(|clock| {
            let returns = &near.returns;
            let word = clock.home_word(now);
            // No Sync comes without a cable: known before the time-out.
            let cable = near.cable.load(Ordering::Relaxed) || word.serving;
            HomeWord {
                number: self.common.words.fetch_add(1, Ordering::Relaxed) + 1,
                resumes: self.home.acked.load(Ordering::SeqCst),
                returns: self.rejoins.load(Ordering::Relaxed) + returns.load(Ordering::Relaxed),
                time: word.time.filter(|_| cable),
                ..word
            }
        })
    }

    fn run(&self) {
        let mut feet = Feet::default();
        let mut resumes = None;
        let mut asked_again_ns = 0;
        while !self.stop.load(Ordering::Relaxed) {
            if self.home_stopped.load(Ordering::Relaxed) {
                recover(&self.lead).end(local_now_ns());
                self.stop.store(true, Ordering::Relaxed);
                break;
            }
            self.look_at(&mut feet);
            let sockets = self.sockets();
            let now = local_now_ns();
            let word = self.word(now);
            if resumes.replace(word.resumes) != Some(word.resumes) {
                self.drain.store(true, Ordering::SeqCst);
            }
            let (due, gives) = {
                let mut lead = recover(&self.lead);
                lead.tick(word, now);
                (lead.poll(now), lead.sends())
            };
            // Only who gives time is asked for it: held longer, the socket
            // would take the requests from another clock on this computer.
            if (!gives || now >= asked_again_ns) && !sockets.be_asked(gives) {
                asked_again_ns = now + ASKED_AGAIN_NS;
            }
            for Transmit {
                port,
                bytes,
                report,
                ..
            } in due
            {
                let left = sockets.send(port, &bytes);
                let (Some(Sent::Sync(sequence)), Some(left)) = (report, left) else {
                    continue;
                };
                // Home's word again: the time may have changed, or the
                // computer slept, since the Sync was made.
                let now = local_now_ns();
                let word = self.word(now);
                let follow_up = {
                    let mut lead = recover(&self.lead);
                    lead.tick(word, now);
                    lead.sent(sequence, left)
                };
                if let Some(bytes) = follow_up {
                    sockets.send(Port::General, &bytes);
                }
            }
            let due = recover(&self.lead).next_due_ns();
            std::thread::sleep(until_next_pass(due, local_now_ns()));
        }
    }

    /// Reads the state of both interfaces. These calls take none of the locks
    /// that a driver may hold for long.
    fn look_at(&self, feet: &mut Feet) {
        let now = local_now_ns();
        self.common.near.look(now);
        let found = recover(&self.found).take();
        let foot = self.sockets().foot.clone();
        if let Some(found) = found {
            self.take_found(&foot, feet, found);
        }
        let up = match foot.state() {
            FootState::Up(index) => index == foot.index,
            FootState::Unknown => true,
            FootState::Down(_) | FootState::Absent => false,
        };
        let mut between = false;
        if now >= feet.cables_ns {
            feet.cables_ns = now + CABLES_NS;
            let cables = net::interface_link_ups(&foot.name);
            // Out and in again between two looks.
            between = found_again(feet.cables, cables);
            feet.cables = cables;
        }
        let mut lead = recover(&self.lead);
        if between {
            lead.foot(false, feet.refused, now);
        }
        lead.foot(up && !feet.missing, feet.refused, now);
    }

    /// Its interface as last listed: made again, or with another address in the
    /// same subnet, it needs new sockets, and in another subnet it is in another
    /// network.
    fn take_found(&self, foot: &Foot, feet: &mut Feet, found: Found) {
        let Some(at) = found.foot else {
            feet.missing = !found.other_address;
            feet.refused = found.other_address.then_some(LeadRefusal::OtherSubnet);
            return;
        };
        feet.missing = false;
        feet.refused = found.wireless.then_some(LeadRefusal::Wireless);
        if (at.index, at.address) != (foot.index, foot.address) {
            // Joining a group may wait for the system: this port's thread alone.
            if let Ok(sockets) = Sockets::open(&at) {
                *recover(&self.sockets) = Arc::new(sockets);
            }
        }
    }

    fn listen(&self) {
        let mut buf = [0u8; 1500];
        let mut address = self.sockets().foot.address;
        let mut arrivals = Arrivals::on(address, self.on_link_only);
        let mut sleeps = self.home.monitor().cursor();
        while !self.stop.load(Ordering::Relaxed) {
            let sockets = self.sockets();
            if sockets.foot.address != address {
                address = sockets.foot.address;
                arrivals = Arrivals::on(address, self.on_link_only);
            }
            let asked = sockets.asked();
            let mut all = vec![&sockets.event, &sockets.general];
            all.extend(asked.as_ref().map(|asked| &asked.socket));
            if self.drain.swap(false, Ordering::SeqCst) {
                for socket in &all {
                    drain_queued(socket);
                }
            }
            let Ok(Some(ready)) = net::wait_readable(&all, Duration::from_millis(50)) else {
                continue;
            };
            let (received, addressing, on) = match net::recv_addressed_on(all[ready], &mut buf) {
                Ok(heard) => heard,
                Err(error) => {
                    if !net::is_timeout(&error) && !net::is_datagram_error(&error) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    continue;
                }
            };
            let here = on == Some(sockets.foot.index);
            if !here || arrivals.hear(addressing, on, local_now_ns()) == Heard::OffLink {
                self.elsewhere.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let message = &buf[..received.length];
            let source = addressing.source.map(|from| *from.ip());
            // After a sleep the time from before it is not to be given: the
            // other thread may not have noticed yet.
            sleeps.check();
            let reply = {
                let mut lead = recover(&self.lead);
                if sleeps.recording() || !lead.awake(sleeps.seen()) {
                    continue;
                }
                lead.hear(message, received.arrival_ns, source)
            };
            let Some(reply) = reply else { continue };
            match reply_to(message, addressing, ptp::GENERAL_PORT) {
                Some(to) => {
                    let _ = Foot::send_now(&sockets.general, &to_unicast(reply), to);
                }
                None => {
                    sockets.send(Port::General, &reply);
                }
            }
        }
    }
}
