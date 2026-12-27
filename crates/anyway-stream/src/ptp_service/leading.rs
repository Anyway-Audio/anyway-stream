// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A [`LeadingPort`]: the rules of [`crate::leading_port`] on real sockets,
//! beside a [`PtpService`] that follows home's clock.
//!
//! Its sockets are held to its own interface, so nothing heard there comes
//! to the clock at home, and it reads that clock and never writes to it. Its
//! messages are stamped in software.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    drain_queued, recover, reply_to, to_unicast, until_next_pass, Arrivals, Heard, PtpService,
    Shared,
};
use crate::foot::{Foot, FootState, LINUX_SO_FAR};
use crate::leading_port::{
    Answer, BothSeen, HomeWord, Lead, LeadChange, LeadConfig, LeadRefusal, LeadStatus,
};
use crate::net::{self, local_now_ns, LinkKind};
use crate::ordinary_clock::{mix, Port, Sent, Transmit};
use crate::proto::ptp;
use crate::ptp_neighbour::Neighbour;
use crate::timestamping::departures::{Departure, Departures};
use crate::timestamping::DepartureStamps;

/// How often the interfaces' addresses are read again.
const ADDRESSES_NS: i64 = 1_000_000_000;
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
            let _ = self.general.send_to(bytes, to(ptp::GENERAL_PORT));
            return None;
        }
        let send = || self.event.send_to(bytes, to(ptp::EVENT_PORT));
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

struct Leading {
    lead: Mutex<Lead>,
    home: Arc<Shared>,
    /// Set when home's service is dropped: nobody keeps its clock then.
    home_stopped: Arc<AtomicBool>,
    /// Times home's interface was found again ([`PtpService::interface_rejoins`]).
    rejoins: Arc<AtomicU64>,
    sockets: Mutex<Arc<Sockets>>,
    stop: AtomicBool,
    /// Set by a sleep: what is queued from before it is thrown away.
    drain: AtomicBool,
    /// Messages not heard for where they came from.
    elsewhere: AtomicU64,
    /// Whether only senders on the interface's own subnets are heard.
    on_link_only: bool,
}

/// A second port of a [`PtpService`]'s clock, that gives the time of the
/// service's network to another one. Stops when dropped, and when the service
/// is.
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
    /// and while it leads a network already.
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
        let sockets = Sockets::open(foot)?;
        let seed = mix(now as u64 ^ u64::from_be_bytes(word.identity.0));
        let path_trace = config.path_trace;
        let lead = Lead::new(config, self.domain, minor_version, word.identity, seed, now);
        self.clock.with(|clock| clock.set_leads(Some(path_trace)));
        let port = LeadingPort {
            leading: Arc::new(Leading {
                lead: Mutex::new(lead),
                home: self.clock.clone(),
                home_stopped: self.stop.clone(),
                rejoins: self.rejoins.clone(),
                sockets: Mutex::new(Arc::new(sockets)),
                stop: AtomicBool::new(false),
                drain: AtomicBool::new(false),
                elsewhere: AtomicU64::new(0),
                on_link_only: self.on_link_only,
            }),
        };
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
                sends.run(home);
            })?;
        Ok(port)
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
        self.end();
        self.leading.stop.store(true, Ordering::Relaxed);
        self.leading.home.with(|clock| clock.set_leads(None));
    }
}

/// What is known of the two interfaces.
struct Feet {
    /// Home's, and whether it had a cable; times it was found again.
    near: Foot,
    home_cable: bool,
    returns: u64,
    /// Cables found so far on each, where the system counts them.
    cables: [Option<u64>; 2],
    cables_ns: i64,
    addresses_ns: i64,
    refused: Option<LeadRefusal>,
    /// The address is not on any interface.
    missing: bool,
}

impl Leading {
    fn sockets(&self) -> Arc<Sockets> {
        recover(&self.sockets).clone()
    }

    /// Home's word now, noticing a sleep first.
    fn word(&self, feet: &Feet) -> HomeWord {
        let mut word = self.home.with(|clock| clock.home_word(local_now_ns()));
        word.resumes = self.home.acked.load(Ordering::SeqCst);
        word.returns = self.rejoins.load(Ordering::Relaxed) + feet.returns;
        if !feet.home_cable && !word.serving {
            // No Sync comes without a cable: known before the time-out.
            word.time = None;
        }
        word
    }

    fn run(&self, home: Foot) {
        let mut feet = Feet {
            home_cable: true,
            returns: 0,
            cables: [None; 2],
            cables_ns: 0,
            addresses_ns: local_now_ns() + ADDRESSES_NS,
            refused: None,
            missing: false,
            near: home,
        };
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
            let word = self.word(&feet);
            if resumes.replace(word.resumes) != Some(word.resumes) {
                self.drain.store(true, Ordering::SeqCst);
            }
            let now = local_now_ns();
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
                let word = self.word(&feet);
                let follow_up = {
                    let mut lead = recover(&self.lead);
                    lead.tick(word, local_now_ns());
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

    /// Reads the state of both interfaces.
    fn look_at(&self, feet: &mut Feet) {
        let now = local_now_ns();
        let foot = self.sockets().foot.clone();
        if now >= feet.addresses_ns {
            feet.addresses_ns = now + ADDRESSES_NS;
            self.look_for(&foot, feet);
        }
        let home_cable = !matches!(feet.near.state(), FootState::Down(_) | FootState::Absent);
        if home_cable && !feet.home_cable {
            feet.returns += 1;
        }
        feet.home_cable = home_cable;
        let up = match foot.state() {
            FootState::Up(index) => index == foot.index,
            FootState::Unknown => true,
            FootState::Down(_) | FootState::Absent => false,
        };
        let mut between = false;
        if now >= feet.cables_ns {
            feet.cables_ns = now + CABLES_NS;
            let cables = [&feet.near, &foot].map(|foot| net::interface_link_ups(&foot.name));
            let again = |n: usize| {
                let (before, now): (Option<u64>, Option<u64>) = (feet.cables[n], cables[n]);
                before.zip(now).is_some_and(|(before, now)| now != before)
            };
            // Out and in again between two looks.
            let home_again = again(0);
            between = again(1);
            feet.cables = cables;
            feet.returns += u64::from(home_again);
        }
        let mut lead = recover(&self.lead);
        if between {
            lead.foot(false, feet.refused, now);
        }
        lead.foot(up && !feet.missing, feet.refused, now);
    }

    /// Looks for the interface by its address: made again it needs new
    /// sockets, and with another address it is in another network.
    fn look_for(&self, foot: &Foot, feet: &mut Feet) {
        if let Ok(home) = Foot::at(feet.near.address) {
            feet.near = home;
        }
        match Foot::at(foot.address) {
            Ok(found) => {
                feet.missing = false;
                let wireless = found.link_kind() == LinkKind::Wireless;
                feet.refused = wireless.then_some(LeadRefusal::Wireless);
                if found.index != foot.index {
                    if let Ok(sockets) = Sockets::open(&found) {
                        *recover(&self.sockets) = Arc::new(sockets);
                    }
                }
            }
            Err(_) => {
                // Its interface with another address, or none.
                let held = net::interfaces()
                    .into_iter()
                    .filter(|(name, _)| *name == foot.name)
                    .map(|(_, address)| address)
                    .collect::<Vec<Ipv4Addr>>();
                feet.missing = held.is_empty();
                feet.refused = (!held.is_empty()).then_some(LeadRefusal::OtherSubnet);
            }
        }
    }

    fn listen(&self) {
        let mut buf = [0u8; 1500];
        let mut arrivals = Arrivals::on(self.sockets().foot.address, self.on_link_only);
        let mut sleeps = self.home.monitor().cursor();
        while !self.stop.load(Ordering::Relaxed) {
            let sockets = self.sockets();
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
                    let _ = sockets.general.send_to(&to_unicast(reply), to);
                }
                None => {
                    sockets.send(Port::General, &reply);
                }
            }
        }
    }
}
