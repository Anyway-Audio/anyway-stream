// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The sockets of a clock that follows by address
//! ([`crate::ptp_unicast`]): bound to the interface's own address, never in
//! a group, and opened again when the interface gets another address.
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
    let broadcast = net::subnet_broadcast(interface);
    for address in unicast.masters.iter() {
        let std::net::IpAddr::V4(ip) = address.ip() else {
            return Some(format!("{}: PTP runs over IPv4 only so far", address.ip()));
        };
        let own = ip == interface || net::interface_index_and_netmask(ip).is_some();
        if own {
            return Some(format!("{ip} is this machine's own address"));
        }
        if ip.is_loopback() != interface.is_loopback() {
            return Some(format!("{ip} cannot be reached from {interface}"));
        }
        if Some(ip) == broadcast {
            return Some(format!(
                "{ip} is not the address of one machine: it is the broadcast address of \
                 {interface}'s subnet"
            ));
        }
    }
    None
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
}

/// Opens both ports at `address`, for this program alone.
fn open_pair(address: Ipv4Addr, network: Network) -> io::Result<(Pair, Option<String>)> {
    let open = |port| {
        net::open_ptp_at(address, port, true).map_err(|error| match error.kind() {
            io::ErrorKind::AddrInUse => io::Error::new(
                error.kind(),
                format!(
                    "another program on this machine holds PTP port {port} (another Anyway \
                     program, or ptp4l). A clock that follows by address needs both PTP \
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
    };
    Ok((pair, warning))
}

impl ByAddress {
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
                || pair.general.send_to(&bytes, to),
            );
            return Vec::new();
        }
        // One at a time there: the kernel's numbers are counted.
        let sent = pair.departures.send(&pair.event, || {
            SockRef::from(&pair.event).set_ttl_v4(ttl)?;
            pair.event.send_to(&bytes, to)
        });
        match (sent, transmit.report) {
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
        match open_pair(now, self.network) {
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
    let (pair, dscp_warning) = open_pair(interface, network)?;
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
        name: net::interfaces()
            .into_iter()
            .find(|(_, ip)| *ip == interface)
            .map(|(name, _)| name),
        pair: Mutex::new(Arc::new(pair)),
        opened: AtomicU64::new(0),
        marking_lost: marking_lost.clone(),
        unaddressed: AtomicU64::new(0),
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
