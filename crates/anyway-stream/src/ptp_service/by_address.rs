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

/// How often the interface's address is looked at.
const LOOK_NS: i64 = 1_000_000_000;

/// Why `config` cannot follow by address as asked, on `interface`.
pub(super) fn refusal(config: &PtpConfig, interface: Ipv4Addr) -> Option<String> {
    let unicast = &config.unicast;
    if unicast.serve || unicast.clients.iter().next().is_some() {
        return serving_refusal(config, interface);
    }
    if unicast.masters.is_empty() {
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
        .masters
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
    if !unicast.masters.is_empty() {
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
    event: UdpSocket,
    general: UdpSocket,
    /// When event messages left, by the kernel's numbering of this socket.
    departures: Departures,
    /// Whether the kernel stamps what arrives.
    stamps: bool,
    /// Held over each send on the general socket, whose marking and time to
    /// live are set for that send.
    general_sending: Mutex<()>,
    /// Clients whose Syncs do not leave.
    gone: Mutex<Gone>,
}

/// How long the stamp of a client's Sync is waited for. It is most often
/// there when the call returns; an address looked up first (ARP) answers in
/// less.
const CLIENT_STAMP_WAIT: Duration = Duration::from_millis(1);
/// How long a client whose Sync did not leave is sent none: twice as long
/// each time, from the first to the last of these.
const GONE_NS: (i64, i64) = (250_000_000, 2_000_000_000);

/// Clients that seem gone: a Sync to an address nobody answers for waits in
/// the system and never leaves. Going on at the full rate for as long as
/// was granted would hold up the Syncs of all others, by the wait for a
/// stamp that never comes and by the room the waiting ones take.
#[derive(Default)]
struct Gone(Vec<(Ipv4Addr, i64, i64)>);

impl Gone {
    /// Whether a Sync to `ip` is held back at `now_ns`.
    fn holds(&self, ip: Ipv4Addr, now_ns: i64) -> bool {
        self.0
            .iter()
            .any(|&(at, until, _)| at == ip && now_ns < until)
    }

    /// Notes whether a Sync to `ip` left.
    fn sent(&mut self, ip: Ipv4Addr, left: bool, now_ns: i64) {
        let known = self.0.iter().position(|&(at, ..)| at == ip);
        match (known, left) {
            (Some(n), true) => {
                self.0.swap_remove(n);
            }
            (Some(n), false) => {
                let (_, until, wait) = &mut self.0[n];
                *wait = (*wait * 2).min(GONE_NS.1);
                *until = now_ns + *wait;
            }
            (None, true) => {}
            (None, false) => {
                // No client is served that long without being heard.
                self.0
                    .retain(|&(_, until, _)| now_ns - until < 600_000_000_000);
                self.0.push((ip, now_ns + GONE_NS.0, GONE_NS.0));
            }
        }
    }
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
    let (mut warning, mut stamps) = (None, true);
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
            if let Some(index) = net::interface_index(address) {
                let _ = net::hold_unicast_to_interface(socket, index);
            }
        }
    }
    let departures = Departures::default();
    departures.ask(&event);
    let pair = Pair {
        address,
        event,
        general,
        departures,
        stamps,
        general_sending: Mutex::new(()),
        gone: Mutex::default(),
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

/// Holds back a flood of requests before they reach the clock, by the
/// address they come from: 8 a second and 8 at once for each of 256 lots of
/// addresses, twice what the clock answers one. So at most 2048 a second
/// are looked at, and a client is held back only by a flood from its own
/// lot. It keeps nothing of anybody.
pub(super) struct Sieve(Vec<crate::ordinary_clock::Bucket>);

impl Default for Sieve {
    fn default() -> Self {
        Sieve(vec![crate::ordinary_clock::Bucket::full(8, 0); 256])
    }
}

impl Sieve {
    pub(super) fn passes(&mut self, from: Option<SocketAddrV4>, now_ns: i64) -> bool {
        let Some(from) = from else {
            return false;
        };
        let lot = from
            .ip()
            .octets()
            .into_iter()
            .fold(0, |lot, octet| lot ^ octet);
        let bucket = &mut self.0[usize::from(lot)];
        let passes = bucket.ready(8, 8, now_ns);
        if passes {
            bucket.take();
        }
        passes
    }
}

/// Tells the clock the subnets around `interface`.
pub(super) fn tell_now(clock: &mut OrdinaryClock, interface: Ipv4Addr) {
    clock.set_subnets(surroundings(interface).1);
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
        let (_, subnets) = surroundings(sockets.pair().address);
        clock.with(|clock| clock.set_subnets(subnets));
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
            let _ = marked_send(
                bytes.first().is_some_and(|b| clock_class(b & 0x0f)),
                &self.marking_lost,
                |tos| socket.set_tos_v4(tos),
                || send_now(&pair.general, &bytes, to),
            );
            return Vec::new();
        }
        // One at a time there: the kernel's numbers are counted.
        let send = || {
            SockRef::from(&pair.event).set_ttl_v4(ttl)?;
            send_now(&pair.event, &bytes, to)
        };
        let sent = if matches!(transmit.report, Some(Sent::UnicastSync { .. })) {
            let now = local_now_ns();
            if recover(&pair.gone).holds(*to.ip(), now) {
                return Vec::new();
            }
            let sent = pair
                .departures
                .send_to_client(&pair.event, CLIENT_STAMP_WAIT, send);
            let left = matches!(sent, Ok(Departure::Kernel(_) | Departure::Between(..)));
            recover(&pair.gone).sent(*to.ip(), left, now);
            sent
        } else {
            pair.departures.send(&pair.event, send)
        };
        match (sent, transmit.report) {
            // Counted, but kept out of what the clock says of itself to all:
            // these sockets are timed by other means than the groups' may be.
            (Ok(departure), Some(report @ Sent::UnicastSync { .. })) => {
                clock.departures.note(departure);
                let left = match departure {
                    Departure::Kernel(at) => at,
                    Departure::Between(before, after) | Departure::Missed(before, after) => {
                        before + (after - before) / 2
                    }
                };
                clock.with(|clock| clock.sent(report, left))
            }
            (Ok(departure), Some(report)) => clock.left(report, departure),
            _ => Vec::new(),
        }
    }

    /// Looks whether the interface still has the sockets' address. When it
    /// has another, or has it again, they are opened anew. Gives whether
    /// there is one now, and whether they are new.
    fn look(&self, was_away: bool) -> (bool, bool) {
        let address = self.pair().address;
        if address.is_loopback() {
            return (true, false);
        }
        let all = net::interfaces();
        let there = all.iter().any(|(_, ip)| *ip == address);
        if there && !was_away {
            return (true, false);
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
            // It may be back under another index.
            if let Some(index) = net::interface_index(address) {
                let _ = net::hold_unicast_to_interface(socket, index);
            }
        }
        if held {
            self.opened.fetch_add(1, Ordering::Release);
        }
        (held, held)
    }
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_whose_syncs_do_not_leave_is_sent_fewer_until_one_does() {
        let mut gone = Gone::default();
        let (dead, live) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
        let mut sent = 0;
        // 8 a second for 60 s.
        for n in 0..480i64 {
            let now = n * 125_000_000;
            if !gone.holds(dead, now) {
                sent += 1;
                gone.sent(dead, false, now);
            }
            assert!(!gone.holds(live, now));
            gone.sent(live, true, now);
        }
        assert!((30..=36).contains(&sent), "{sent}");
        gone.sent(dead, true, 60_000_000_000);
        assert!(!gone.holds(dead, 60_000_000_000));
        assert!(gone.0.is_empty());
    }

    #[test]
    fn a_flood_is_held_back_by_where_it_comes_from() {
        let mut sieve = Sieve::default();
        let from = |last| Some(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, last), 320));
        // 100,000 a second from 200 addresses for a second, and one client
        // of another that asks twice.
        let mut passed = 0;
        let mut client = 0;
        for n in 0..100_000i64 {
            let now = 1_000_000_000 + n * 10_000;
            passed += u32::from(sieve.passes(from((n % 200) as u8), now));
            if n % 50_000 == 49_999 {
                client += u32::from(sieve.passes(from(250), now));
            }
        }
        assert!((1_600..=3_400).contains(&passed), "{passed}");
        assert_eq!(client, 2);
        assert!(!sieve.passes(None, 0));
    }
}
