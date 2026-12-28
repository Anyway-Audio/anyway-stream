// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The sockets of a clock that follows or serves by address
//! ([`crate::ptp_unicast`]): bound to the interface's own address, never in
//! a group, and opened again when the interface gets another address.
//!
//! A clock that serves by address has them beside its sockets on the
//! groups. Whatever is sent to its address arrives here then: the
//! Delay_Reqs of hybrid followers and management too, which are handled,
//! and answered, just as before.
//!
//! **Alone on the ports.** Of two sockets on a port, one bound to the
//! machine's address and one bound to any, the system hands every datagram
//! sent to that address to the first (measured on Linux, 2026-12-25). Beside
//! another PTP program, such a clock would take the Delay_Reqs sent to that
//! program, whose followers would go without a path delay and not know why.
//! So it takes the ports for itself, and does not start when they are held.
//!
//! **How far messages go.** To a clock address a person gave, with a time
//! to live of 64; everything else (answers to management) with 1, so that
//! no forged request makes this machine send beyond its link.

use super::*;
use crate::ordinary_clock::Bucket;
use crate::ptp_unicast::{on_subnets, UnicastClients, MAX_LISTED};

// Elsewhere no stamp is ever read.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod to_clients;

use to_clients::ToClients;

/// How often the interface's address is looked at.
const LOOK_NS: i64 = 1_000_000_000;

/// Why `config` cannot follow by address as asked, on `interface`.
pub(super) fn refusal(config: &PtpConfig, interface: Ipv4Addr) -> Option<String> {
    let unicast = &config.unicast;
    if unicast.serve || unicast.clients.iter().next().is_some() {
        return serving_refusal(config, interface);
    }
    if unicast.leaders.is_empty() {
        return None;
    }
    if config.serve != Serve::Never {
        return Some(format!(
            "a clock given the addresses of the clocks to follow gives no time to others \
             (asked for {:?}): follow only (Serve::Never), or give no address",
            config.serve
        ));
    }
    let mechanism = config
        .delay_mechanism
        .unwrap_or(config.profile.default_delay_mechanism());
    if mechanism != DelayMechanism::E2E {
        return Some(
            "clocks are followed by address with the delay request-response mechanism \
             only: the peer delay mechanism measures one link"
                .into(),
        );
    }
    let range = crate::ptp_unicast::DURATION_RANGE_S;
    if !range.contains(&unicast.duration_s) {
        return Some(format!(
            "{} s is outside {} to {} s, for which messages can be asked at a time \
             (IEEE 1588-2019 A.9.4.2)",
            unicast.duration_s,
            range.start(),
            range.end()
        ));
    }
    unicast
        .leaders
        .iter()
        .find_map(|address| unreachable_from(address, interface))
}

/// Why `config` cannot serve by address as asked, on `interface`.
fn serving_refusal(config: &PtpConfig, interface: Ipv4Addr) -> Option<String> {
    let unicast = &config.unicast;
    if !unicast.serve {
        return Some(
            "clients are listed for a clock that serves by address, and serving by \
             address was not asked for"
                .into(),
        );
    }
    if !unicast.leaders.is_empty() {
        return Some(
            "a clock that follows by address gives no time to others, by address or \
             otherwise: give clock addresses, or serve"
                .into(),
        );
    }
    if config.serve == Serve::Never {
        return Some("a clock that only follows has no time to serve by address".into());
    }
    let mechanism = config
        .delay_mechanism
        .unwrap_or(config.profile.default_delay_mechanism());
    if mechanism != DelayMechanism::E2E {
        return Some(
            "clients are served by address with the delay request-response mechanism only".into(),
        );
    }
    unicast
        .clients
        .iter()
        .find_map(|address| unreachable_from(address, interface))
}

/// Why nothing can be sent to `address` from `interface`.
fn unreachable_from(
    address: crate::ptp_unicast::UnicastAddress,
    interface: Ipv4Addr,
) -> Option<String> {
    let std::net::IpAddr::V4(ip) = address.ip() else {
        return Some(format!("{}: PTP runs over IPv4 only so far", address.ip()));
    };
    if ip == interface || net::interface_index_and_netmask(ip).is_some() {
        return Some(format!("{ip} is this machine's own address"));
    }
    if ip.is_loopback() != interface.is_loopback() {
        return Some(format!("{ip} cannot be reached from {interface}"));
    }
    (Some(ip) == net::subnet_broadcast(interface)).then(|| {
        format!(
            "{ip} is not the address of one machine: it is the broadcast address of \
             {interface}'s subnet"
        )
    })
}

/// The two sockets at one address.
struct Pair {
    address: Ipv4Addr,
    /// The index of the interface they are held to; 0 for none.
    index: AtomicU32,
    event: UdpSocket,
    general: UdpSocket,
    /// When event messages left, by the kernel's numbering of this socket:
    /// of a clock that follows. One that serves has `to_clients` for that.
    departures: Departures,
    /// Whether the kernel stamps what arrives.
    stamps: bool,
    /// Held over each send on the general socket, whose marking and time to
    /// live are set for that send.
    general_sending: Mutex<()>,
    to_clients: ToClients,
}

/// The sockets of a clock that follows by address, and what is needed to
/// open them again.
pub(super) struct ByAddress {
    network: Network,
    /// The interface's name, by which it is found again under another
    /// address.
    name: Option<String>,
    pair: Mutex<Arc<Pair>>,
    /// Goes up each time the pair is replaced.
    opened: AtomicU64,
    marking_lost: Arc<AtomicBool>,
    unaddressed: AtomicU64,
    /// Whether it has the ports to itself; otherwise the groups' sockets
    /// of the same clock hold them too.
    alone: bool,
    /// Whom a clock that serves by address answers.
    reach: Option<Reach>,
}

/// Opens both ports at `address`, for this program alone.
fn open_pair(
    address: Ipv4Addr,
    network: Network,
    alone: bool,
) -> io::Result<(Pair, Option<String>)> {
    let open = |port| {
        net::open_ptp_at(address, port, alone).map_err(|error| match error.kind() {
            io::ErrorKind::AddrInUse => io::Error::new(
                error.kind(),
                format!(
                    "another program on this machine holds PTP port {port} (another Anyway \
                     program, or ptp4l). A clock that follows or serves by address needs both PTP \
                     ports to itself: it would take the messages sent to that program, \
                     whose followers would lose their path delay. Stop the other program \
                     first"
                ),
            ),
            _ => port_error(error, port),
        })
    };
    let event = open(network.event_port)?;
    let general = open(network.general_port)?;
    let (mut warning, mut stamps, mut held) = (None, true, 0);
    for socket in [&event, &general] {
        // The multicast interface is set although nothing is sent to a
        // group: the marking comes with it.
        let this = configure_socket(socket, address, network)?;
        warning = warning.or(this);
        net::enable_destination_address(socket);
        stamps &= net::enable_rx_timestamps(socket);
        // Out by the interface it was told to use, whatever the routes say:
        // the answers come to its address.
        if !address.is_loopback() {
            if let Some(index) = crate::link::interface_index(address, None) {
                let _ = net::hold_unicast_to_interface(socket, index);
                held = index;
            }
        }
    }
    let (departures, to_clients) = (Departures::default(), ToClients::default());
    if alone {
        departures.ask(&event);
    } else {
        to_clients.ask(&event);
        // As much as the system allows: what waits for clients that are
        // gone takes of it.
        let _ = SockRef::from(&event).set_send_buffer_size(1 << 20);
    }
    let pair = Pair {
        address,
        index: AtomicU32::new(held),
        event,
        general,
        departures,
        stamps,
        general_sending: Mutex::new(()),
        to_clients,
    };
    Ok((pair, warning))
}

/// Fails when another program holds a PTP port at `address`, by opening both
/// for this one alone and closing them.
pub(super) fn ports_are_free(address: Ipv4Addr, network: Network) -> io::Result<()> {
    open_pair(address, network, true).map(|_| ())
}

/// The interface's name, by its address.
fn name_of(interface: Ipv4Addr) -> Option<String> {
    net::interfaces()
        .into_iter()
        .find(|(_, ip)| *ip == interface)
        .map(|(name, _)| name)
}

/// Who may be served by address: as the clock has it ([`crate::ptp_unicast
/// ::serve`]), for the threads that hear.
pub(super) struct Reach {
    domain: u8,
    listed: Vec<Ipv4Addr>,
    subnets: Mutex<Vec<(Ipv4Addr, Ipv4Addr)>>,
}

impl Reach {
    fn new(domain: u8, clients: &UnicastClients) -> Self {
        let ip = |address: crate::ptp_unicast::UnicastAddress| match address.ip() {
            std::net::IpAddr::V4(ip) => Some(ip),
            std::net::IpAddr::V6(_) => None,
        };
        Reach {
            domain,
            listed: clients.iter().filter_map(ip).collect(),
            subnets: Mutex::default(),
        }
    }

    fn subnets_are(&self, subnets: &[(Ipv4Addr, Ipv4Addr)]) {
        *recover(&self.subnets) = subnets.to_vec();
    }
}

/// Why a request was dropped before the clock saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sieved {
    /// Not a Signaling message of this domain.
    Unreadable,
    /// Its sender is neither a neighbour nor listed.
    NotListed,
    /// More came from there than are looked at.
    TooMany,
}

/// Lots the neighbours are shared out to.
const LOTS: usize = 256;

/// Holds back a flood of requests before they reach the clock. What is no
/// request to this clock, and what comes from an address that is neither a
/// neighbour's nor listed, goes no further and takes from nobody. Of the
/// rest, 8 a second and 8 at once pass, twice what the clock answers one
/// address: for each listed address by itself, and for each of 256 lots of
/// neighbours. Which lot is whose is drawn at each start, so that nobody
/// knows an address that shares another's. So at most 2304 a second are
/// looked at. To hold back a listed client one must forge its address.
pub(super) struct Sieve {
    listed: [Bucket; MAX_LISTED],
    lots: Vec<Bucket>,
    drawn: RandomState,
}

impl Default for Sieve {
    fn default() -> Self {
        Sieve {
            listed: [Bucket::full(8, 0); MAX_LISTED],
            lots: vec![Bucket::full(8, 0); LOTS],
            drawn: RandomState::new(),
        }
    }
}

impl Sieve {
    pub(super) fn passes(
        &mut self,
        message: &[u8],
        from: Option<SocketAddrV4>,
        reach: &Reach,
        now_ns: i64,
    ) -> Result<(), Sieved> {
        let from = *from.ok_or(Sieved::Unreadable)?.ip();
        let listed = reach.listed.iter().position(|ip| *ip == from);
        if listed.is_none() && !on_subnets(&recover(&reach.subnets), from) {
            return Err(Sieved::NotListed);
        }
        let ours = ptp::signaling::parse(message)
            .is_ok_and(|message| message.header.domain == reach.domain);
        if !ours {
            return Err(Sieved::Unreadable);
        }
        let bucket = match listed {
            Some(n) => &mut self.listed[n % MAX_LISTED],
            None => &mut self.lots[self.drawn.hash_one(from) as usize % LOTS],
        };
        if !bucket.ready(8, 8, now_ns) {
            return Err(Sieved::TooMany);
        }
        bucket.take();
        Ok(())
    }
}

/// Tells the clock and those that hear for it the subnets around the
/// sockets' address.
pub(super) fn tell_now(sockets: &ByAddress, clock: &Shared) {
    // Asked of the system before the clock is held.
    let (_, subnets) = surroundings(sockets.pair().address);
    if let Some(reach) = &sockets.reach {
        reach.subnets_are(&subnets);
    }
    clock.with(|clock| clock.set_subnets(subnets));
}

/// When the interface was last looked at, for a clock that serves by
/// address.
pub(super) struct Looks {
    looked: i64,
    away: bool,
}

impl Looks {
    pub(super) fn new() -> Self {
        Looks {
            looked: local_now_ns(),
            away: false,
        }
    }

    /// Once a second: the sockets at the interface's address are set up
    /// again after it was away, and the clock told its subnets as they are.
    pub(super) fn look_beside(&mut self, sockets: &ByAddress, clock: &Shared) {
        if local_now_ns().saturating_sub(self.looked) < LOOK_NS {
            return;
        }
        self.looked = local_now_ns();
        let (there, _) = sockets.look(self.away);
        self.away = !there;
        tell_now(sockets, clock);
    }
}

/// Sends without ever waiting for room: what waits in the system for an
/// address nobody answers for must not hold up the rest.
fn send_now(socket: &UdpSocket, bytes: &[u8], to: SocketAddrV4) -> io::Result<usize> {
    #[cfg(unix)]
    {
        SockRef::from(socket).send_to_with_flags(bytes, &to.into(), libc::MSG_DONTWAIT)
    }
    #[cfg(not(unix))]
    {
        socket.send_to(bytes, to)
    }
}

impl ByAddress {
    /// The sockets of a clock that serves by address, beside its sockets on
    /// the groups.
    pub(super) fn beside(
        interface: Ipv4Addr,
        network: Network,
        (domain, clients): (u8, &UnicastClients),
        marking_lost: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (pair, _) = open_pair(interface, network, false)?;
        Ok(ByAddress {
            network,
            name: name_of(interface),
            pair: Mutex::new(Arc::new(pair)),
            opened: AtomicU64::new(0),
            marking_lost,
            unaddressed: AtomicU64::new(0),
            alone: false,
            reach: Some(Reach::new(domain, clients)),
        })
    }

    /// Starts the threads that receive on them.
    pub(super) fn receive_beside(
        self: &Arc<Self>,
        clock: &Arc<Shared>,
        groups: &Arc<Sockets>,
        stop: &Arc<AtomicBool>,
    ) -> io::Result<()> {
        let pair = self.pair();
        let arrivals = Arrivals::on(pair.address, false);
        for (name, port, socket) in [
            ("ptp-event-own", Port::Event, pair.event.try_clone()?),
            ("ptp-general-own", Port::General, pair.general.try_clone()?),
        ] {
            let outgoing = Outgoing::Clients(groups.clone(), self.clone());
            spawn_receiver(name, port, socket, arrivals.clone(), clock, outgoing, stop)?;
        }
        Ok(())
    }

    /// Whom it answers, for a clock that serves by address.
    pub(super) fn reach(&self) -> Option<&Reach> {
        self.reach.as_ref()
    }

    /// For the thread that hears the event port of a clock that serves by
    /// address: waits up to 50 ms for a message, and sends the Follow_Ups of
    /// the Syncs whose departure the system says meanwhile. Whether there is
    /// something to read.
    pub(super) fn wait(&self, clock: &Shared) -> bool {
        #[cfg(target_os = "linux")]
        {
            let pair = self.pair();
            let (stamps, readable) = to_clients::wait(&pair.event, &pair.to_clients);
            for (report, departure) in stamps {
                for follow_up in follow_up(clock, report, departure) {
                    self.send_one(&pair, clock, follow_up, None);
                }
            }
            readable
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = clock;
            true
        }
    }

    #[cfg(feature = "test-hooks")]
    pub(super) fn withhold_stamps(&self) {
        self.pair().to_clients.withhold_stamps();
    }

    /// Sends one message that has an address, and gives what follows it.
    pub(super) fn send_to_one(&self, clock: &Shared, transmit: Transmit) -> Vec<Transmit> {
        self.send_one(&self.pair(), clock, transmit, None)
    }

    fn pair(&self) -> Arc<Pair> {
        recover(&self.pair).clone()
    }

    pub(super) fn network(&self) -> Network {
        self.network
    }

    pub(super) fn unaddressed(&self) -> u64 {
        self.unaddressed.load(Ordering::Relaxed)
    }

    /// For the thread receiving on `port`: its new socket and address, when
    /// they were opened again since it last asked.
    pub(super) fn replaced(&self, port: Port, seen: &mut u64) -> Option<(UdpSocket, Ipv4Addr)> {
        let opened = self.opened.load(Ordering::Acquire);
        if opened == *seen {
            return None;
        }
        let pair = self.pair();
        let socket = match port {
            Port::Event => pair.event.try_clone(),
            Port::General => pair.general.try_clone(),
        };
        // Tried again at the next pass if the system gives no handle now.
        let socket = socket.ok()?;
        *seen = opened;
        Some((socket, pair.address))
    }

    /// Sends messages, reporting departure times, until nothing more
    /// follows: each to its own address, the general ones without to
    /// `reply_to` (the replies to one received message). One that has
    /// neither is not sent, and never to a group.
    pub(super) fn send(
        &self,
        clock: &Shared,
        transmits: Vec<Transmit>,
        mut reply_to: Option<SocketAddrV4>,
    ) {
        let pair = self.pair();
        let mut pending = transmits;
        while !pending.is_empty() {
            let mut next = Vec::new();
            for transmit in pending {
                next.extend(self.send_one(&pair, clock, transmit, reply_to));
            }
            pending = next;
            reply_to = None;
        }
    }

    fn send_one(
        &self,
        pair: &Pair,
        clock: &Shared,
        transmit: Transmit,
        reply_to: Option<SocketAddrV4>,
    ) -> Vec<Transmit> {
        let port = match transmit.port {
            Port::Event => self.network.event_port,
            Port::General => self.network.general_port,
        };
        let given = transmit.to.map(|to| (to.ip(), to.ttl()));
        let (to, ttl, bytes) = match (given, transmit.port, reply_to) {
            (Some((std::net::IpAddr::V4(ip), ttl)), ..) => {
                (SocketAddrV4::new(ip, port), ttl, transmit.bytes)
            }
            (None, Port::General, Some(asker)) => (asker, 1, to_unicast(transmit.bytes)),
            _ => {
                self.unaddressed.fetch_add(1, Ordering::Relaxed);
                return Vec::new();
            }
        };
        if transmit.port == Port::General {
            let _one_at_a_time = recover(&pair.general_sending);
            let socket = SockRef::from(&pair.general);
            let _ = socket.set_ttl_v4(ttl);
            let sent = marked_send(
                bytes.first().is_some_and(|b| clock_class(b & 0x0f)),
                &self.marking_lost,
                |tos| socket.set_tos_v4(tos),
                || send_now(&pair.general, &bytes, to),
            );
            if self.alone && given.is_some() {
                clock.unsent.note(Port::General, sent.is_ok());
            }
            return Vec::new();
        }
        // One at a time there: the kernel's numbers are counted.
        let send = || {
            SockRef::from(&pair.event).set_ttl_v4(ttl)?;
            send_now(&pair.event, &bytes, to)
        };
        if let Some(report @ Sent::UnicastSync { sequence, .. }) = transmit.report {
            // The multicast Syncs leave by the same driver.
            let stamps_here = clock.departures.stamping();
            let sent = pair
                .to_clients
                .send((*to.ip(), sequence), report, stamps_here, send);
            return match sent {
                Ok(Some(departure)) => follow_up(clock, report, departure),
                // Its stamp is read later, or it was not sent.
                Ok(None) | Err(_) => Vec::new(),
            };
        }
        let sent = pair.departures.send(&pair.event, send);
        if self.alone {
            clock.unsent.note(Port::Event, sent.is_ok());
        }
        match (sent, transmit.report) {
            (Ok(departure), Some(report)) => clock.left(report, departure),
            _ => Vec::new(),
        }
    }

    /// Looks whether the interface still has the sockets' address. When it
    /// has another, or has it again, they are opened anew; when the address
    /// is on another interface, or on one made again (a card put in a
    /// bridge, an adapter plugged in again within a second), they are held
    /// to that. Gives whether there is one now, and whether they are new.
    fn look(&self, was_away: bool) -> (bool, bool) {
        let address = self.pair().address;
        if address.is_loopback() {
            return (true, false);
        }
        let all = net::interfaces();
        let there = all.iter().any(|(_, ip)| *ip == address);
        if there && !was_away {
            let held = self.pair().index.load(Ordering::Relaxed);
            let index = crate::link::interface_index(address, Some(held));
            if index.is_none_or(|index| index == held) {
                return (true, false);
            }
        }
        let now = if there {
            Some(address)
        } else if !self.alone {
            // The clock on the groups waits for its address too.
            None
        } else {
            all.iter()
                .find(|(name, _)| Some(name) == self.name.as_ref())
                .map(|(_, ip)| *ip)
        };
        let Some(now) = now else {
            return (false, false);
        };
        // An address it had before is held by the old sockets.
        if now == address {
            return self.replace_at_same(now);
        }
        match open_pair(now, self.network, self.alone) {
            Ok((pair, _)) => {
                self.replace(pair);
                (true, true)
            }
            Err(_) => (false, false),
        }
    }

    fn replace(&self, pair: Pair) {
        *recover(&self.pair) = Arc::new(pair);
        self.opened.fetch_add(1, Ordering::Release);
    }

    /// The address came back: the sockets bound to it hear again.
    fn replace_at_same(&self, address: Ipv4Addr) -> (bool, bool) {
        let pair = self.pair();
        let mut held = true;
        for socket in [&pair.event, &pair.general] {
            held &= configure_socket(socket, address, self.network).is_ok();
        }
        // It may be back under another index.
        if let Some(index) = crate::link::interface_index(address, None).filter(|_| held) {
            for socket in [&pair.event, &pair.general] {
                held &= net::hold_unicast_to_interface(socket, index).is_ok();
            }
            if held && pair.index.swap(index, Ordering::Relaxed) != index {
                pair.to_clients.forget();
            }
        }
        if held {
            self.opened.fetch_add(1, Ordering::Release);
        }
        (held, held)
    }
}

/// The Follow_Up of a Sync to a client that left as `departure` says.
/// Counted, but kept out of what the clock says of itself to all: these
/// sockets are timed by other means than the groups' may be.
fn follow_up(clock: &Shared, report: Sent, departure: Departure) -> Vec<Transmit> {
    clock.departures.note(departure);
    let left = match departure {
        Departure::Kernel(at) => at,
        Departure::Between(before, after) | Departure::Missed(before, after) => {
            before + (after - before) / 2
        }
    };
    clock.with(|clock| clock.sent(report, left))
}

/// What the clock is told of the address it runs at: its hardware address,
/// and the interface's subnets.
type Surroundings = (Option<[u8; 6]>, Vec<(Ipv4Addr, Ipv4Addr)>);

fn surroundings(address: Ipv4Addr) -> Surroundings {
    if address.is_loopback() {
        return (None, vec![(address, Ipv4Addr::new(255, 0, 0, 0))]);
    }
    let subnets = net::interface_index(address).map_or(Vec::new(), net::interface_addresses);
    (net::hardware_address(address), subnets)
}

fn tell(clock: &mut OrdinaryClock, address: Ipv4Addr, (hardware, subnets): Surroundings) {
    clock.set_port_addresses(address, hardware);
    clock.set_subnets(subnets);
}

/// Starts a clock that follows by address: [`PtpService::launch`] for it.
pub(super) fn launch_follower(
    interface: Ipv4Addr,
    plan: Plan,
    network: Network,
    monitor: &'static SleepMonitor,
) -> io::Result<PtpService> {
    let why_software = match plan.hardware_timestamps {
        HardwareTimestamps::Off => HardwareRefusal::Off,
        HardwareTimestamps::Required => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "hardware timestamps were required: {}",
                    HardwareRefusal::ByAddress.explain()
                ),
            ))
        }
        _ => HardwareRefusal::ByAddress,
    };
    let (pair, dscp_warning) = open_pair(interface, network, true)?;
    let kernel_timestamps = pair.stamps;
    let (event, general) = (pair.event.try_clone()?, pair.general.try_clone()?);
    let mut config = plan.clock;
    config.sequence_seed = RandomState::new().build_hasher().finish();
    let mut ordinary = OrdinaryClock::new(config, plan.own_time);
    tell(&mut ordinary, interface, surroundings(interface));
    let mut shared = Shared::new_on(ordinary, config.domain, monitor);
    shared.hardware_refusal = Some(why_software);
    let clock = Arc::new(shared);
    let arrivals = Arrivals::on(interface, false);
    clock
        .interface_index
        .store(arrivals.index.unwrap_or(0), Ordering::Relaxed);
    clock.own_clock.store(
        u64::from_be_bytes(config.identity.clock.0),
        Ordering::Relaxed,
    );
    let marking_lost = Arc::new(AtomicBool::new(false));
    let sockets = Arc::new(ByAddress {
        network,
        name: name_of(interface),
        pair: Mutex::new(Arc::new(pair)),
        opened: AtomicU64::new(0),
        marking_lost: marking_lost.clone(),
        unaddressed: AtomicU64::new(0),
        alone: true,
        reach: None,
    });
    let stop = Arc::new(AtomicBool::new(false));
    for (name, port, socket) in [
        ("ptp-event", Port::Event, event),
        ("ptp-general", Port::General, general),
    ] {
        spawn_receiver(
            name,
            port,
            socket,
            arrivals.clone(),
            &clock,
            Outgoing::Address(sockets.clone()),
            &stop,
        )?;
    }
    let away = Arc::new(AtomicBool::new(false));
    let rejoins = Arc::new(AtomicU64::new(0));
    {
        let (clock, sockets, stop) = (clock.clone(), sockets.clone(), stop.clone());
        let (away, rejoins) = (away.clone(), rejoins.clone());
        let mut host_time = plan.tracks_system_sync.then(HostTime::new);
        std::thread::Builder::new()
            .name("ptp-timer".into())
            .spawn(move || {
                crate::realtime::promote_current_thread(125_000_000, 100_000);
                let mut looked = local_now_ns();
                while !stop.load(Ordering::Relaxed) {
                    if let Some(host_time) = &mut host_time {
                        host_time.check(&clock);
                    }
                    if local_now_ns().saturating_sub(looked) >= LOOK_NS {
                        looked = local_now_ns();
                        let (there, anew) = sockets.look(away.load(Ordering::SeqCst));
                        away.store(!there, Ordering::SeqCst);
                        if anew {
                            rejoins.fetch_add(1, Ordering::Relaxed);
                            // The address the grants were made to is gone.
                            clock.with(|clock| clock.address_changed(local_now_ns()));
                        }
                        let address = sockets.pair().address;
                        // Asked of the system before the clock is held.
                        let around = surroundings(address);
                        clock.with(|clock| tell(clock, address, around));
                    }
                    let due = clock.with(|clock| clock.poll(local_now_ns()));
                    sockets.send(&clock, due, None);
                    let due = clock.with(|clock| clock.next_due_ns());
                    std::thread::sleep(until_next_pass(due, local_now_ns()));
                }
            })?;
    }
    Ok(PtpService {
        clock,
        stop,
        kernel_timestamps,
        domain: config.domain,
        interface,
        asked_to_lead: false,
        started_ns: local_now_ns(),
        on_link_only: false,
        refused: plan.refused,
        link: plan.link,
        away,
        rejoins,
        resets: Arc::default(),
        identity_this_run_only: false,
        identity_claim: None,
        dscp_warning,
        marking_lost,
        on_link_warning: None,
        advertised: None,
        by_address: Some(sockets),
        leads: Arc::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_that_may_serve_by_address_is_not_refused() {
        let here = Ipv4Addr::new(127, 0, 0, 1);
        let mut config = PtpConfig::prefer(110, 100);
        config.unicast.serve = true;
        assert_eq!(refusal(&config, here), None);
        let client = std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        config.unicast.clients = UnicastClients::new(&[client]).unwrap();
        // One it cannot reach from there is refused, with why.
        assert!(refusal(&config, here).is_some_and(|why| why.contains("cannot be reached")));
    }

    fn asks(domain: u8) -> Vec<u8> {
        let name = |last| anyway_stream_proto::ptp::PortIdentity {
            clock: ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, last]),
            port: 1,
        };
        let header = ptp::Header {
            message_type: ptp::SIGNALING,
            domain,
            flags: ptp::FLAG_UNICAST,
            correction: 0,
            source: name(9),
            sequence_id: 1,
            log_interval: 0x7f,
        };
        let tlv = ptp::signaling::Tlv::Request {
            message_type: ptp::SYNC,
            log_interval: -3,
            duration_s: 300,
        };
        ptp::signaling::write(&header, name(1), &[tlv]).unwrap()
    }

    fn reach(listed: &[Ipv4Addr]) -> Reach {
        let listed: Vec<_> = listed.iter().copied().map(std::net::IpAddr::V4).collect();
        let reach = Reach::new(110, &UnicastClients::new(&listed).unwrap());
        reach.subnets_are(&[(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))]);
        reach
    }

    fn at(ip: Ipv4Addr) -> Option<SocketAddrV4> {
        Some(SocketAddrV4::new(ip, 320))
    }

    #[test]
    fn a_flood_of_neighbours_is_held_back_and_a_listed_client_is_not() {
        let listed = Ipv4Addr::new(198, 51, 100, 9);
        let (mut sieve, reach, asks) = (Sieve::default(), reach(&[listed]), asks(110));
        // 100,000 a second from 200 addresses for a second, and one listed
        // client that asks eight times.
        let (mut passed, mut client) = (0, 0);
        for n in 0..100_000i64 {
            let now = 1_000_000_000 + n * 10_000;
            let neighbour = at(Ipv4Addr::new(192, 0, 2, 10 + (n % 200) as u8));
            passed += u32::from(sieve.passes(&asks, neighbour, &reach, now).is_ok());
            if n % 12_500 == 0 {
                client += u32::from(sieve.passes(&asks, at(listed), &reach, now).is_ok());
            }
        }
        assert!((1_000..=3_400).contains(&passed), "{passed}");
        assert_eq!(client, 8);
        assert_eq!(
            sieve.passes(&asks, None, &reach, 0),
            Err(Sieved::Unreadable)
        );
    }

    /// Before, on 2026-12-26: 100 datagrams of one octet a second, from an
    /// address beyond the router chosen to share the client's lot, took its
    /// time from a listed client.
    #[test]
    fn a_stranger_takes_from_nobody() {
        let client = Ipv4Addr::new(192, 0, 2, 1);
        let (mut sieve, reach, asks) = (Sieve::default(), reach(&[client]), asks(110));
        for n in 0..100_000i64 {
            let now = 1_000_000_000 + n * 1_000_000;
            for (stranger, why) in [
                // One lot with the client, as lots were.
                (Ipv4Addr::new(203, 0, 113, 121), Sieved::NotListed),
                (
                    Ipv4Addr::new(198, 51, 100, (n % 250) as u8),
                    Sieved::NotListed,
                ),
            ] {
                for message in [&asks[..], &[0x0c]] {
                    assert_eq!(sieve.passes(message, at(stranger), &reach, now), Err(why));
                }
            }
            // Nor does what is no request, whoever sends it.
            for message in [&[0x0c][..], &asks[..40], &self::asks(0)] {
                assert_eq!(
                    sieve.passes(message, at(client), &reach, now),
                    Err(Sieved::Unreadable)
                );
            }
            if n % 125 == 0 {
                assert_eq!(sieve.passes(&asks, at(client), &reach, now), Ok(()), "{n}");
            }
        }
    }
}
