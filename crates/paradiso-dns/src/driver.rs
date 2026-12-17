// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The [`browser`](crate::browser) and the [`responder`](crate::responder)
//! on real IPv4 UDP sockets, run by one thread: [`Mdns`]. Needs the
//! `std` feature.
//!
//! ```no_run
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use paradiso_dns::driver::{Mdns, MdnsConfig};
//! use paradiso_dns::responder::ServiceSpec;
//! use paradiso_dns::sd::ServiceType;
//!
//! let mdns = Mdns::start(MdnsConfig::default())?;
//! let oca = ServiceType::new("_oca._tcp", "local")?;
//! let registration = mdns.register(ServiceSpec::new("Amp 1", oca.clone(), 65000))?;
//! let browse = mdns.browse(vec![oca])?;
//! while let Some(event) = browse.recv_timeout(std::time::Duration::from_secs(3)) {
//!     println!("{event:?}");
//! }
//! drop(registration); // its goodbye goes out
//! mdns.shutdown(); // the thread is joined
//! # Ok(())
//! # }
//! ```
//!
//! # The socket
//!
//! One socket per driver, opened by the plan in `socket.rs`, each option
//! checked by a unit test there:
//!
//! * bound to port 5353 with `SO_REUSEADDR`, and `SO_REUSEPORT` on Unix,
//!   so that it shares the port with the system's responder (Avahi,
//!   systemd-resolved, mDNSResponder). On Linux it is bound to the group
//!   224.0.0.251 itself, so that unicast to port 5353, which the system
//!   delivers to one of the sockets sharing it, is never taken from the
//!   system's responder (RFC 6762 §15); on macOS to 0.0.0.0;
//! * `IP_MULTICAST_ALL` off (Linux), so that it hears only the groups it
//!   joined, on the interfaces it joined them on;
//! * joined to the group on each interface used (`IP_ADD_MEMBERSHIP`, by
//!   index on Linux, by address on macOS);
//! * `IP_PKTINFO` on (Linux and macOS): each packet says the interface it
//!   came in on, passed to the state machines as an [`IfIndex`], and the
//!   address it was sent to;
//! * each [`Transmit`] leaves on the interface it
//!   names (`IP_MULTICAST_IF`, set before a packet for another interface
//!   than the last: by index, `ip_mreqn`, on Linux; by the interface's
//!   first address on macOS). Unicast (legacy and QU replies) goes where
//!   the routing table sends it;
//! * `IP_MULTICAST_TTL` and `IP_TTL` 255 (RFC 6762 §11);
//! * `IP_MULTICAST_LOOP` on: responders on this machine, this driver's
//!   own included, hear what is sent.
//!
//! # What is checked on each packet received
//!
//! Before either state machine sees it:
//!
//! 1. It came from IPv4 and fitted the 9000-byte buffer (RFC 6762 §17's
//!    largest packet); a packet cut short is dropped.
//! 2. It came in on an interface the driver uses (by `IP_PKTINFO`). On a
//!    system without `IP_PKTINFO`, only while exactly one is used.
//! 3. It is from the local link (RFC 6762 §11): sent to the group, which
//!    makes it local whatever its source; or, sent to a unicast address
//!    of this machine, from an address on a subnet of the interface it
//!    came in on. Sent to another group: dropped. The IP time to live is
//!    not checked, as §11 allows (only drafts before it checked for 255).
//!
//! Then it goes to the responder and, if it was sent to the group, to
//! every browse (they never ask for unicast answers). A query sent to one
//! of the interface's own addresses is a direct unicast query (RFC 6762
//! §5.5), and goes to `Responder::handle_direct`, which answers it as a
//! QU query. That can happen only on macOS: on Linux the socket is bound
//! to the group, so no unicast packet is ever delivered to it. The state machines
//! check the rest themselves (source port 5353 for responses, opcode,
//! response code; see their documentation).
//!
//! # The thread
//!
//! It owns the socket and the state machines, and sleeps in the receive
//! call until the next deadline of either state machine, the next rescan,
//! or at most [`COMMAND_POLL`] (when it looks at the handles' commands).
//!
//! * Interfaces are listed again every [`MdnsConfig::rescan_interval`]
//!   ([`RESCAN_INTERVAL`] by default): an interface new to the choice is
//!   joined and brought up in the state machines, one gone is left and
//!   brought down there (its instances are reported lost), new addresses
//!   are passed to the responder. A join that fails is tried again at
//!   the next rescan.
//! * The responder claims the host name only once a service is
//!   registered: a driver that only browses sends nothing but queries.
//! * Each browse has its own [`Browser`] and a
//!   bounded channel of [`MdnsConfig::event_capacity`] events. When the
//!   channel is full the thread holds one event and stops taking that
//!   browser's events until there is room; they wait in the browser,
//!   whose queue is bounded by [`BrowseLimits`] (one event per instance,
//!   and `max_events` lost ones) and coalesces: an instance that changes
//!   twice meanwhile is reported once, as it is then. Nothing blocks the
//!   thread, and nothing grows without bound.
//! * Each registration has a bounded channel too. Its events are dropped
//!   when it is full, and counted ([`Registration::dropped_events`]), but
//!   [`Registration::instance`] and [`Registration::is_live`] are kept
//!   current by the thread whatever the consumer does.
//! * The handles' commands go through a bounded queue; a caller blocks
//!   only while it is full, the thread never.
//! * [`Mdns::shutdown`] (and the drop of the last handle): the responder
//!   says goodbye for every service and the host's addresses (twice, 250
//!   ms apart), the thread sends that for at most [`SHUTDOWN_LIMIT`],
//!   leaves the groups and ends, and is joined.
//!
//! # Loopback
//!
//! Linux's loopback interface does not carry the `MULTICAST` flag
//! (flags 0x9: UP and LOOPBACK), yet joining a group on it, sending to
//! the group with `IP_MULTICAST_IF` set to it and receiving work, with
//! `IP_PKTINFO` naming it (measured; see `docs/STATUS.md`). So loopback,
//! when included, is used whatever its flags say. A time to live of 0
//! keeps a multicast packet on the machine: it is looped back to the
//! sockets that joined, and not transmitted.
//!
//! # Not done
//!
//! IPv6; registering through the system's daemon (later tasks); a link
//! that goes down and up between two rescans is not seen as such.

mod interfaces;
mod socket;

use std::boxed::Box;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::string::String;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::vec::Vec;

pub use interfaces::{list_interfaces, InterfaceChoice, InterfaceInfo};

use crate::browser::{BrowseEvent, BrowseLimits, Browser};
use crate::name::Name;
use crate::responder::{
    Responder, ResponderError, ResponderEvent, ResponderLimits, ServiceId, ServiceSpec,
};
use crate::sd::{IfIndex, ServiceType, Transmit};
use crate::Txt;
use socket::SocketPlan;

/// How often interfaces are listed again, by default.
pub const RESCAN_INTERVAL: Duration = Duration::from_secs(5);
/// The longest the thread sleeps before it looks at the handles'
/// commands: how late a command may be taken up.
pub const COMMAND_POLL: Duration = Duration::from_millis(50);
/// The longest a shutdown spends sending goodbyes (the responder's take
/// 250 ms).
pub const SHUTDOWN_LIMIT: Duration = Duration::from_millis(1500);
/// Events a browse or a registration channel holds, by default.
pub const EVENT_CAPACITY: usize = 64;
/// Commands waiting for the thread, at most.
const COMMAND_QUEUE: usize = 64;
/// The largest packet received (RFC 6762 §17).
const MAX_PACKET: usize = 9000;

/// How a driver runs. Non-exhaustive: start from
/// [`MdnsConfig::default`] and set fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MdnsConfig {
    /// The host name the responder claims, such as `amp-1.local`, once a
    /// service is registered. `None`: the system's host name with `-mdns`
    /// after it, in `local` (`desk-mdns.local`), where the system's name
    /// can be read without a system call (Linux:
    /// `/proc/sys/kernel/hostname`), else `mdns-host.local`; never the
    /// system's own name, which the system's responder publishes with
    /// records of its own. A conflict renames it in any case
    /// (`desk-mdns-2.local`).
    pub host: Option<Name>,
    /// Which interfaces are used. Default:
    /// [`InterfaceChoice::AllMulticast`].
    pub interfaces: InterfaceChoice,
    /// Whether [`InterfaceChoice::AllMulticast`] takes loopback too.
    /// Default `false`. A given list takes loopback when it names it.
    pub include_loopback: bool,
    /// How often interfaces are listed again. Default
    /// [`RESCAN_INTERVAL`].
    pub rescan_interval: Duration,
    /// For each browse's state machine.
    pub browse_limits: BrowseLimits,
    /// For the responder.
    pub responder_limits: ResponderLimits,
    /// Events each browse and registration channel holds. Default
    /// [`EVENT_CAPACITY`]; at least 1 is used.
    pub event_capacity: usize,
    /// Browses at once. Default 16. Each holds up to what
    /// `browse_limits` says (3.46 MB at the defaults).
    pub max_browses: usize,
    /// The responder's random seed (RFC 6762's random delays). `None`:
    /// from the standard library's random hash keys, the time and the
    /// process id.
    pub seed: Option<u64>,
}

impl Default for MdnsConfig {
    fn default() -> Self {
        MdnsConfig {
            host: None,
            interfaces: InterfaceChoice::AllMulticast,
            include_loopback: false,
            rescan_interval: RESCAN_INTERVAL,
            browse_limits: BrowseLimits::default(),
            responder_limits: ResponderLimits::default(),
            event_capacity: EVENT_CAPACITY,
            max_browses: 16,
            seed: None,
        }
    }
}

/// Why a call to the driver failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MdnsError {
    /// The driver has stopped (shut down, or its thread ended).
    Stopped,
    /// The responder refused it.
    Responder(ResponderError),
    /// [`MdnsConfig::max_browses`] browses run already.
    TooManyBrowses,
}

impl fmt::Display for MdnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MdnsError::Stopped => f.write_str("the multicast DNS driver has stopped"),
            MdnsError::Responder(error) => write!(f, "{error}"),
            MdnsError::TooManyBrowses => f.write_str("too many browses at once"),
        }
    }
}

impl std::error::Error for MdnsError {}

impl From<MdnsError> for io::Error {
    fn from(error: MdnsError) -> Self {
        io::Error::other(error)
    }
}

/// What the thread has counted since it started, and the interfaces it
/// uses now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DriverStats {
    /// Packets received.
    pub received: u64,
    /// Packets passed to the state machines.
    pub accepted: u64,
    /// Dropped: longer than 9000 bytes.
    pub truncated: u64,
    /// Dropped: on an interface not used, or none known.
    pub wrong_interface: u64,
    /// Dropped: not from the local link (RFC 6762 §11).
    pub off_link: u64,
    /// Packets sent.
    pub sent: u64,
    /// Sends the system refused.
    pub send_errors: u64,
    /// Packets not sent: for an interface not used, to an address that
    /// may not be sent to (another group, IPv6, or off this machine in a
    /// test).
    pub refused: u64,
    /// Receive calls that failed.
    pub receive_errors: u64,
    /// Joins of the group that failed (tried again at the next rescan).
    pub join_errors: u64,
    /// Interface listings that failed (the interfaces in use are kept).
    pub rescan_errors: u64,
    /// Rescans done.
    pub rescans: u64,
    /// Passes of the thread's loop.
    pub passes: u64,
    /// Browse events held because a consumer's channel was full, now.
    pub browse_events_held: usize,
    /// The interfaces used now, with their addresses.
    pub interfaces: Vec<(IfIndex, Vec<Ipv4Addr>)>,
}

/// For tests only, behind the `test-hooks` feature, not a stable
/// interface: where [`Mdns::start_for_test`] runs instead of multicast
/// DNS's group and port.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct TestNetwork {
    /// A group of the test's own, not 224.0.0.251.
    pub group: Ipv4Addr,
    /// A port of the test's own, not 5353.
    pub port: u16,
}

enum Command {
    Browse {
        types: Vec<ServiceType>,
        events: SyncSender<BrowseEvent>,
        reply: SyncSender<Result<u64, MdnsError>>,
    },
    StopBrowse(u64),
    Register {
        spec: ServiceSpec,
        state: Arc<RegistrationState>,
        events: SyncSender<ResponderEvent>,
        reply: SyncSender<Result<ServiceId, MdnsError>>,
    },
    Update {
        id: ServiceId,
        txt: Option<Txt>,
        port: Option<u16>,
        reply: SyncSender<Result<(), MdnsError>>,
    },
    Withdraw(ServiceId),
    Stats(SyncSender<DriverStats>),
    Shutdown,
}

/// What every handle shares: the way to the thread, and the thread.
struct Shared {
    commands: SyncSender<Command>,
    /// Of each browse's and registration's channel.
    capacity: usize,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Shared {
    fn send(&self, command: Command) -> Result<(), MdnsError> {
        self.commands.send(command).map_err(|_| MdnsError::Stopped)
    }

    fn ask<T>(&self, make: impl FnOnce(SyncSender<T>) -> Command) -> Result<T, MdnsError> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.send(make(reply))?;
        // The thread answers every command it takes; one that ends drops
        // the commands it has not taken, and with them the reply.
        answer.recv().map_err(|_| MdnsError::Stopped)
    }

    fn stop(&self) {
        let thread = self.thread.lock().ok().and_then(|mut t| t.take());
        if let Some(thread) = thread {
            let _ = self.commands.send(Command::Shutdown);
            let _ = thread.join();
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A multicast DNS driver: one thread, one socket, the responder and
/// any number of browses. See the [module documentation](self).
///
/// Cloning shares the driver. It stops when [`Mdns::shutdown`] is
/// called, or when the last `Mdns`, [`BrowseHandle`] and
/// [`Registration`] are dropped.
#[derive(Clone)]
pub struct Mdns {
    shared: Arc<Shared>,
}

impl fmt::Debug for Mdns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mdns").finish_non_exhaustive()
    }
}

impl Mdns {
    /// Opens the socket on port 5353, beside the system's responder, and
    /// starts the thread. Fails if the socket cannot be opened or bound,
    /// or if the host name or the responder's limits cannot work
    /// (`InvalidInput`). The interfaces are listed before it returns.
    pub fn start(config: MdnsConfig) -> io::Result<Mdns> {
        Self::start_with(config, SocketPlan::production())
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: starts a driver as [`Mdns::start`] does, but on the
    /// loopback interface only (whatever `config` chooses), on the
    /// group and port in `network`, with a multicast time to live of 0
    /// (nothing is transmitted: packets are looped back on this machine)
    /// and unicast to loopback addresses only. Refuses multicast DNS's
    /// own group or port.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn start_for_test(mut config: MdnsConfig, network: TestNetwork) -> io::Result<Mdns> {
        use crate::sd::{MDNS_GROUP_V4, MDNS_PORT};
        if network.port == MDNS_PORT
            || network.group == MDNS_GROUP_V4
            || !network.group.is_multicast()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a test driver needs a group and a port of its own",
            ));
        }
        config.interfaces = InterfaceChoice::Addresses(std::vec![Ipv4Addr::LOCALHOST]);
        config.include_loopback = true;
        Self::start_with(
            config,
            SocketPlan::loopback_test(network.group, network.port),
        )
    }

    fn start_with(config: MdnsConfig, plan: SocketPlan) -> io::Result<Mdns> {
        let host = match &config.host {
            Some(host) => host.clone(),
            None => system_host(),
        };
        let seed = config.seed.unwrap_or_else(|| random_seed(&host));
        let responder = Responder::new(host, seed, config.responder_limits.clone())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let socket = plan.open()?;
        let (commands, inbox) = mpsc::sync_channel(COMMAND_QUEUE);
        let capacity = config.event_capacity.max(1);
        let mut driver = Driver {
            socket,
            plan,
            started: Instant::now(),
            interfaces: BTreeMap::new(),
            sending_on: None,
            browses: Vec::new(),
            next_browse: 1,
            responder,
            responding: false,
            registrations: BTreeMap::new(),
            stats: DriverStats::default(),
            next_rescan: 0,
            config,
        };
        let now = driver.now();
        driver.rescan(now);
        let thread = std::thread::Builder::new()
            .name("paradiso-mdns".into())
            .spawn(move || driver.run(inbox))?;
        Ok(Mdns {
            shared: Arc::new(Shared {
                commands,
                capacity,
                thread: Mutex::new(Some(thread)),
            }),
        })
    }

    /// Starts browsing for `types` on every interface used: a new
    /// [`Browser`] of its own, whose events come
    /// through the handle. Dropping the handle stops it.
    pub fn browse(&self, types: Vec<ServiceType>) -> Result<BrowseHandle, MdnsError> {
        let (events, receiver) = mpsc::sync_channel(self.shared.capacity);
        let id = self
            .shared
            .ask(|reply| Command::Browse {
                types,
                events,
                reply,
            })
            .and_then(|r| r)?;
        Ok(BrowseHandle {
            shared: self.shared.clone(),
            id,
            events: receiver,
        })
    }

    /// Registers a service with the responder, which probes its name on
    /// every interface it is published on and announces it. The first
    /// registration starts the claim of the host name. Dropping the
    /// handle withdraws it (goodbye).
    pub fn register(&self, spec: ServiceSpec) -> Result<Registration, MdnsError> {
        let (events, receiver) = mpsc::sync_channel(self.shared.capacity);
        let state = Arc::new(RegistrationState {
            instance: Mutex::new(spec.instance.clone()),
            live: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
        });
        let id = self
            .shared
            .ask(|reply| Command::Register {
                spec,
                state: state.clone(),
                events,
                reply,
            })
            .and_then(|r| r)?;
        Ok(Registration {
            shared: self.shared.clone(),
            id,
            events: receiver,
            state,
            withdrawn: false,
        })
    }

    /// What the thread has counted, and the interfaces it uses now.
    pub fn stats(&self) -> Result<DriverStats, MdnsError> {
        self.shared.ask(Command::Stats)
    }

    /// Stops the driver for every handle: goodbyes are sent (for at most
    /// [`SHUTDOWN_LIMIT`]), the groups left, the socket closed and the
    /// thread joined. Later calls on any handle fail with
    /// [`MdnsError::Stopped`]. Doing it again does nothing.
    pub fn shutdown(&self) {
        self.shared.stop();
    }
}

/// A browse started by [`Mdns::browse`]. Stops when dropped.
pub struct BrowseHandle {
    shared: Arc<Shared>,
    id: u64,
    events: Receiver<BrowseEvent>,
}

impl fmt::Debug for BrowseHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowseHandle")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl BrowseHandle {
    /// The next event, if one is waiting. Never waits.
    pub fn next_event(&self) -> Option<BrowseEvent> {
        self.events.try_recv().ok()
    }

    /// The next event, waiting for it at most `wait`. `None` if none
    /// came, or if the driver has stopped.
    pub fn recv_timeout(&self, wait: Duration) -> Option<BrowseEvent> {
        self.events.recv_timeout(wait).ok()
    }
}

impl Drop for BrowseHandle {
    fn drop(&mut self) {
        let _ = self.shared.send(Command::StopBrowse(self.id));
    }
}

/// What the thread keeps current for a [`Registration`].
#[derive(Debug)]
struct RegistrationState {
    instance: Mutex<String>,
    live: AtomicBool,
    dropped: AtomicU64,
}

/// A service registered by [`Mdns::register`]. Withdrawn (goodbye) when
/// dropped, or by [`Registration::unregister`].
pub struct Registration {
    shared: Arc<Shared>,
    id: ServiceId,
    events: Receiver<ResponderEvent>,
    state: Arc<RegistrationState>,
    withdrawn: bool,
}

impl fmt::Debug for Registration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registration")
            .field("id", &self.id)
            .field("instance", &self.instance())
            .finish_non_exhaustive()
    }
}

impl Registration {
    /// The responder's id for the service.
    pub fn id(&self) -> ServiceId {
        self.id
    }

    /// The instance name the service now claims: the one registered, or
    /// the one a conflict renamed it to.
    pub fn instance(&self) -> String {
        self.state
            .instance
            .lock()
            .map(|name| name.clone())
            .unwrap_or_default()
    }

    /// Whether the service has finished probing and is announced
    /// (`ResponderEvent::Live` has come) under [`Registration::instance`].
    pub fn is_live(&self) -> bool {
        self.state.live.load(Ordering::Acquire)
    }

    /// Events dropped because this registration's channel was full.
    pub fn dropped_events(&self) -> u64 {
        self.state.dropped.load(Ordering::Relaxed)
    }

    /// The next event for this service (`Live`, `Renamed`), or for the
    /// host (`HostRenamed`, `EventsDropped`), if one is waiting.
    pub fn next_event(&self) -> Option<ResponderEvent> {
        self.events.try_recv().ok()
    }

    /// As [`Registration::next_event`], waiting at most `wait`.
    pub fn recv_timeout(&self, wait: Duration) -> Option<ResponderEvent> {
        self.events.recv_timeout(wait).ok()
    }

    /// Changes the TXT pairs, the port, or both, announced again at once
    /// (RFC 6762 §8.4, which asks for no more than ten a minute: that is
    /// the caller's to keep).
    pub fn update(&self, txt: Option<Txt>, port: Option<u16>) -> Result<(), MdnsError> {
        let id = self.id;
        self.shared
            .ask(|reply| Command::Update {
                id,
                txt,
                port,
                reply,
            })
            .and_then(|r| r)
    }

    /// Withdraws the service: its goodbye goes out (twice, 250 ms apart).
    pub fn unregister(mut self) {
        self.withdraw();
    }

    fn withdraw(&mut self) {
        if !self.withdrawn {
            self.withdrawn = true;
            let _ = self.shared.send(Command::Withdraw(self.id));
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.withdraw();
    }
}

/// An interface in use.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Active {
    /// Its addresses and netmasks.
    addresses: Vec<(Ipv4Addr, Ipv4Addr)>,
    /// The address it was joined by (macOS joins by address).
    joined_by: Ipv4Addr,
}

struct Browse {
    id: u64,
    browser: Browser,
    events: SyncSender<BrowseEvent>,
    /// One event the channel had no room for.
    held: Option<BrowseEvent>,
    /// The consumer is gone.
    closed: bool,
}

struct Registered {
    state: Arc<RegistrationState>,
    events: SyncSender<ResponderEvent>,
}

/// The thread's state.
struct Driver {
    socket: UdpSocket,
    plan: SocketPlan,
    config: MdnsConfig,
    started: Instant,
    interfaces: BTreeMap<IfIndex, Active>,
    /// The interface `IP_MULTICAST_IF` names now.
    sending_on: Option<IfIndex>,
    browses: Vec<Browse>,
    next_browse: u64,
    responder: Responder,
    /// A service has been registered: the responder is told of
    /// interfaces from then on.
    responding: bool,
    registrations: BTreeMap<ServiceId, Registered>,
    stats: DriverStats,
    next_rescan: u64,
}

impl Driver {
    /// Monotonic milliseconds since the driver started.
    fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn run(mut self, inbox: Receiver<Command>) {
        let mut buf: Box<[u8]> = std::vec![0u8; MAX_PACKET].into_boxed_slice();
        loop {
            loop {
                match inbox.try_recv() {
                    Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => {
                        self.finish();
                        return;
                    }
                    Ok(command) => self.command(command),
                    Err(TryRecvError::Empty) => break,
                }
            }
            self.stats.passes += 1;
            let now = self.now();
            if now >= self.next_rescan {
                self.rescan(now);
            }
            self.pump(now);
            let wait = self.wait(now);
            match socket::receive(&self.socket, &mut buf, wait) {
                Ok(Some(received)) => {
                    let now = self.now();
                    self.packet(&received, &buf[..received.length], now);
                }
                Ok(None) => {}
                Err(_) => {
                    self.stats.receive_errors += 1;
                    // Not a busy loop on a socket that keeps failing.
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// How long to wait for a packet: until the next deadline, at most
    /// [`COMMAND_POLL`].
    fn wait(&self, now: u64) -> Duration {
        let deadlines = self
            .browses
            .iter()
            .filter_map(|b| b.browser.next_deadline())
            .chain(
                self.responding
                    .then(|| self.responder.next_deadline())
                    .flatten(),
            )
            .chain(core::iter::once(self.next_rescan));
        let next = deadlines.min().unwrap_or(u64::MAX);
        let poll = COMMAND_POLL.as_millis() as u64;
        Duration::from_millis(next.saturating_sub(now).clamp(1, poll))
    }

    fn command(&mut self, command: Command) {
        let now = self.now();
        match command {
            Command::Browse {
                types,
                events,
                reply,
            } => {
                let answer = if self.browses.len() >= self.config.max_browses {
                    Err(MdnsError::TooManyBrowses)
                } else {
                    let mut browser = Browser::new(types, self.config.browse_limits.clone());
                    for (index, active) in &self.interfaces {
                        browser.interface_up(*index, &ipv4(&active.addresses), now);
                    }
                    let id = self.next_browse;
                    self.next_browse += 1;
                    self.browses.push(Browse {
                        id,
                        browser,
                        events,
                        held: None,
                        closed: false,
                    });
                    Ok(id)
                };
                let _ = reply.send(answer);
            }
            Command::StopBrowse(id) => self.browses.retain(|b| b.id != id),
            Command::Register {
                spec,
                state,
                events,
                reply,
            } => {
                if !self.responding {
                    self.responding = true;
                    for (index, active) in &self.interfaces {
                        self.responder
                            .interface_up(*index, &ipv4(&active.addresses), now);
                    }
                }
                let answer = self
                    .responder
                    .register(spec, now)
                    .map_err(MdnsError::Responder);
                if let Ok(id) = answer {
                    self.registrations.insert(id, Registered { state, events });
                }
                let _ = reply.send(answer);
            }
            Command::Update {
                id,
                txt,
                port,
                reply,
            } => {
                let answer = self
                    .responder
                    .update(id, txt, port, now)
                    .map_err(MdnsError::Responder);
                let _ = reply.send(answer);
            }
            Command::Withdraw(id) => {
                self.responder.withdraw(id, now);
                self.registrations.remove(&id);
            }
            Command::Stats(reply) => {
                let mut stats = self.stats.clone();
                stats.browse_events_held = self.browses.iter().filter(|b| b.held.is_some()).count();
                stats.interfaces = self
                    .interfaces
                    .iter()
                    .map(|(index, active)| (*index, ipv4(&active.addresses)))
                    .collect();
                let _ = reply.send(stats);
            }
            Command::Shutdown => {}
        }
    }

    /// Lists the interfaces, and joins, leaves and tells the state
    /// machines what changed.
    fn rescan(&mut self, now: u64) {
        let rescan = u64::try_from(self.config.rescan_interval.as_millis()).unwrap_or(u64::MAX);
        self.next_rescan = now.saturating_add(rescan.max(1));
        self.stats.rescans += 1;
        let listed = match list_interfaces() {
            Ok(listed) => listed,
            Err(_) => {
                self.stats.rescan_errors += 1;
                return;
            }
        };
        let chosen = interfaces::select(
            &listed,
            &self.config.interfaces,
            self.config.include_loopback,
            self.plan.loopback_only,
        );
        for change in plan_changes(&self.interfaces, &chosen) {
            match change {
                Change::Gone { index, joined_by } => {
                    let _ = socket::leave(&self.socket, self.plan.group, index, joined_by);
                    self.interfaces.remove(&index);
                    self.bring_down(index, now);
                }
                Change::Readdressed {
                    index,
                    addresses,
                    rejoin,
                } => {
                    if let Some((left, joined)) = rejoin {
                        let _ = socket::leave(&self.socket, self.plan.group, index, left);
                        if socket::join(&self.socket, self.plan.group, index, joined).is_err() {
                            // Down until a rescan joins it again as new.
                            self.stats.join_errors += 1;
                            self.interfaces.remove(&index);
                            self.bring_down(index, now);
                            continue;
                        }
                        // IP_MULTICAST_IF named the old address (macOS).
                        if self.sending_on == Some(index) {
                            self.sending_on = None;
                        }
                    }
                    if let Some(active) = self.interfaces.get_mut(&index) {
                        active.addresses = addresses.clone();
                        if let Some((_, joined)) = rejoin {
                            active.joined_by = joined;
                        }
                    }
                    if self.responding {
                        self.responder.interface_up(index, &ipv4(&addresses), now);
                    }
                }
                Change::New { index, addresses } => {
                    let joined_by = addresses[0].0;
                    if socket::join(&self.socket, self.plan.group, index, joined_by).is_err() {
                        self.stats.join_errors += 1;
                        continue;
                    }
                    let plain = ipv4(&addresses);
                    self.interfaces.insert(
                        index,
                        Active {
                            addresses,
                            joined_by,
                        },
                    );
                    for browse in &mut self.browses {
                        browse.browser.interface_up(index, &plain, now);
                    }
                    if self.responding {
                        self.responder.interface_up(index, &plain, now);
                    }
                }
            }
        }
    }

    /// An interface no longer used: the state machines forget it.
    fn bring_down(&mut self, index: IfIndex, now: u64) {
        for browse in &mut self.browses {
            browse.browser.interface_down(index, now);
        }
        if self.responding {
            self.responder.interface_down(index);
        }
        if self.sending_on == Some(index) {
            self.sending_on = None;
        }
    }

    /// Takes a packet, if it passes the checks of the module
    /// documentation.
    fn packet(&mut self, received: &socket::Received, bytes: &[u8], now: u64) {
        self.stats.received += 1;
        if received.truncated {
            self.stats.truncated += 1;
            return;
        }
        let index = match received.interface {
            Some(index) => index,
            // No IP_PKTINFO here: only with a single interface in use.
            None if self.interfaces.len() == 1 => *self.interfaces.keys().next().unwrap(),
            None => {
                self.stats.wrong_interface += 1;
                return;
            }
        };
        let Some(active) = self.interfaces.get(&index) else {
            self.stats.wrong_interface += 1;
            return;
        };
        let local = match received.destination {
            Some(to) if to == self.plan.group => true,
            Some(to) if to.is_multicast() => false,
            _ => interfaces::on_subnet(&active.addresses, *received.from.ip()),
        };
        if !local {
            self.stats.off_link += 1;
            return;
        }
        // Sent to one of this interface's own addresses: direct unicast
        // (RFC 6762 §5.5). Only where the socket is not bound to the
        // group (macOS, Windows): on Linux it is, and no unicast reaches
        // it.
        let direct = received
            .destination
            .is_some_and(|to| !to.is_multicast() && active.addresses.iter().any(|(a, _)| *a == to));
        // The browsers take only what was sent to the group (they never
        // ask for unicast answers, §6). A packet whose destination the
        // system does not say is not taken: it may be unicast from a
        // spoofed source on the subnet, from anywhere (Linux, macOS and
        // Windows all say it).
        let to_group = received.destination == Some(self.plan.group);
        self.stats.accepted += 1;
        let from = self.plan.source(received.from);
        if to_group {
            for browse in &mut self.browses {
                browse.browser.handle(index, from, bytes, now);
            }
        }
        if self.responding {
            if direct {
                self.responder.handle_direct(index, from, bytes, now);
            } else {
                self.responder.handle(index, from, bytes, now);
            }
        }
        self.pump(now);
    }

    /// Runs the timers, sends what is due and hands out events.
    fn pump(&mut self, now: u64) {
        for slot in 0..self.browses.len() {
            while let Some(transmit) = self.browses[slot].browser.poll_transmit(now) {
                self.send(transmit);
            }
            deliver(&mut self.browses[slot]);
        }
        self.browses.retain(|b| !b.closed);
        if self.responding {
            while let Some(transmit) = self.responder.poll_transmit(now) {
                self.send(transmit);
            }
            while let Some(event) = self.responder.poll_event() {
                self.route(event);
            }
        }
    }

    /// A responder event, to the registration it is for (or to every
    /// one, for the host's), never waiting.
    fn route(&mut self, event: ResponderEvent) {
        let for_one = match &event {
            ResponderEvent::Live { id, instance } => {
                if let Some(registered) = self.registrations.get(id) {
                    if let Ok(mut name) = registered.state.instance.lock() {
                        name.clone_from(instance);
                    }
                    registered.state.live.store(true, Ordering::Release);
                }
                Some(*id)
            }
            ResponderEvent::Renamed { id, to, .. } => {
                if let Some(registered) = self.registrations.get(id) {
                    if let Ok(mut name) = registered.state.instance.lock() {
                        name.clone_from(to);
                    }
                    registered.state.live.store(false, Ordering::Release);
                }
                Some(*id)
            }
            _ => None,
        };
        for (id, registered) in &self.registrations {
            if for_one.is_some_and(|one| one != *id) {
                continue;
            }
            if let Err(TrySendError::Full(_)) = registered.events.try_send(event.clone()) {
                registered.state.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn send(&mut self, transmit: Transmit) {
        let Some(active) = self.interfaces.get(&transmit.interface) else {
            self.stats.refused += 1;
            return;
        };
        let Some(to) = self.plan.destination(transmit.to) else {
            self.stats.refused += 1;
            return;
        };
        if to.ip().is_multicast() && self.sending_on != Some(transmit.interface) {
            let address = active.joined_by;
            if socket::send_on(&self.socket, transmit.interface, address).is_err() {
                self.stats.send_errors += 1;
                return;
            }
            self.sending_on = Some(transmit.interface);
        }
        match self.socket.send_to(&transmit.bytes, to) {
            Ok(_) => self.stats.sent += 1,
            Err(_) => self.stats.send_errors += 1,
        }
    }

    /// Goodbyes, for at most [`SHUTDOWN_LIMIT`], then the groups are
    /// left.
    fn finish(&mut self) {
        self.browses.clear();
        if self.responding {
            let start = Instant::now();
            let now = self.now();
            self.responder.shutdown(now);
            loop {
                let now = self.now();
                while let Some(transmit) = self.responder.poll_transmit(now) {
                    self.send(transmit);
                }
                let Some(next) = self.responder.next_deadline() else {
                    break;
                };
                if start.elapsed() >= SHUTDOWN_LIMIT {
                    break;
                }
                let wait = next.saturating_sub(self.now()).clamp(1, 50);
                std::thread::sleep(Duration::from_millis(wait));
            }
        }
        for (index, active) in &self.interfaces {
            let _ = socket::leave(&self.socket, self.plan.group, *index, active.joined_by);
        }
    }
}

/// What a rescan changes for one interface.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    /// No longer chosen, or no longer there: leave it.
    Gone { index: IfIndex, joined_by: Ipv4Addr },
    /// Its addresses changed. `rejoin`: the address it was joined by is
    /// gone, so leave by that one and join by this one (macOS joins, and
    /// sets `IP_MULTICAST_IF`, by address; on Linux, by index, this is
    /// harmless).
    Readdressed {
        index: IfIndex,
        addresses: Vec<(Ipv4Addr, Ipv4Addr)>,
        rejoin: Option<(Ipv4Addr, Ipv4Addr)>,
    },
    /// Newly chosen: join it by its first address.
    New {
        index: IfIndex,
        addresses: Vec<(Ipv4Addr, Ipv4Addr)>,
    },
}

/// What a rescan must do to go from the interfaces in use to those
/// `chosen` (each of which has an address): those gone first, then, in
/// the order chosen, those readdressed or new.
fn plan_changes(current: &BTreeMap<IfIndex, Active>, chosen: &[InterfaceInfo]) -> Vec<Change> {
    let mut changes: Vec<Change> = current
        .iter()
        .filter(|(index, _)| !chosen.iter().any(|c| c.index == **index))
        .map(|(index, active)| Change::Gone {
            index: *index,
            joined_by: active.joined_by,
        })
        .collect();
    for interface in chosen {
        let Some(&(first, _)) = interface.addresses.first() else {
            continue;
        };
        match current.get(&interface.index) {
            Some(active) if active.addresses == interface.addresses => {}
            Some(active) => {
                let kept = interface
                    .addresses
                    .iter()
                    .any(|(a, _)| *a == active.joined_by);
                changes.push(Change::Readdressed {
                    index: interface.index,
                    addresses: interface.addresses.clone(),
                    rejoin: (!kept).then_some((active.joined_by, first)),
                });
            }
            None => changes.push(Change::New {
                index: interface.index,
                addresses: interface.addresses.clone(),
            }),
        }
    }
    changes
}

/// Hands a browse's events to its channel while there is room.
fn deliver(browse: &mut Browse) {
    loop {
        let Some(event) = browse.held.take().or_else(|| browse.browser.poll_event()) else {
            return;
        };
        match browse.events.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(event)) => {
                browse.held = Some(event);
                return;
            }
            Err(TrySendError::Disconnected(_)) => {
                browse.closed = true;
                return;
            }
        }
    }
}

fn ipv4(addresses: &[(Ipv4Addr, Ipv4Addr)]) -> Vec<Ipv4Addr> {
    addresses.iter().map(|(address, _)| *address).collect()
}

/// The host name claimed by default: the system's host name with
/// `-mdns` after it, in `local` (`desk-mdns.local`), where the system's
/// name can be read without a system call; else `mdns-host.local`. Not
/// the system's own name: the system's responder (Avahi, mDNSResponder)
/// publishes that already, with its own set of records (AAAA too), which
/// ours (A only, and an NSEC saying so) would contradict. Bytes that
/// cannot go in a host name label (RFC 952 letters, digits and hyphens)
/// become hyphens.
fn system_host() -> Name {
    let read = if cfg!(target_os = "linux") {
        std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
    } else {
        None
    };
    host_from(read.as_deref())
}

fn host_from(system: Option<&str>) -> Name {
    let label: String = system
        .and_then(|text| text.trim().split('.').next())
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(48)
        .collect();
    let label = label.trim_matches('-');
    let label = if label.is_empty() {
        String::from("mdns-host")
    } else {
        std::format!("{label}-mdns")
    };
    Name::from_labels([label.as_bytes(), b"local"])
        .unwrap_or_else(|_| Name::from_labels([&b"mdns-host"[..], b"local"]).unwrap_or_default())
}

/// A seed unlike another process's or another driver's.
fn random_seed(host: &Name) -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    host.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    std::time::SystemTime::now().hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_name_from_the_system() {
        assert_eq!(host_from(Some("amp-1\n")).to_string(), "amp-1-mdns.local");
        assert_eq!(
            host_from(Some("rack.example.com")).to_string(),
            "rack-mdns.local"
        );
        assert_eq!(host_from(Some("my_box")).to_string(), "my-box-mdns.local");
        assert_eq!(host_from(Some("")).to_string(), "mdns-host.local");
        assert_eq!(host_from(None).to_string(), "mdns-host.local");
    }

    fn info(index: u32, addresses: &[[u8; 4]]) -> InterfaceInfo {
        InterfaceInfo {
            index: IfIndex(index),
            name: std::format!("if{index}"),
            addresses: addresses
                .iter()
                .map(|a| (Ipv4Addr::from(*a), Ipv4Addr::new(255, 255, 255, 0)))
                .collect(),
            loopback: false,
            up: true,
            multicast: true,
        }
    }

    fn active(addresses: &[[u8; 4]], joined_by: [u8; 4]) -> Active {
        Active {
            addresses: info(0, addresses).addresses,
            joined_by: Ipv4Addr::from(joined_by),
        }
    }

    #[test]
    fn a_rescan_joins_leaves_and_rejoins_when_the_joined_address_goes() {
        let mut current = BTreeMap::new();
        current.insert(IfIndex(2), active(&[[192, 0, 2, 1]], [192, 0, 2, 1]));
        current.insert(IfIndex(3), active(&[[198, 51, 100, 1]], [198, 51, 100, 1]));
        current.insert(
            IfIndex(4),
            active(&[[203, 0, 113, 1], [203, 0, 113, 2]], [203, 0, 113, 1]),
        );
        let chosen = [
            // Its only address replaced (a new DHCP lease, say): the
            // address it was joined by (and is sent from, on macOS) is
            // gone, so it is left and joined again by the new one.
            info(2, &[[192, 0, 2, 7]]),
            // 3 is gone. 4 lost an address, but not the one it was
            // joined by: nothing to rejoin.
            info(4, &[[203, 0, 113, 1]]),
            info(5, &[[192, 0, 2, 200]]),
        ];
        let changes = plan_changes(&current, &chosen);
        assert_eq!(
            changes,
            [
                Change::Gone {
                    index: IfIndex(3),
                    joined_by: Ipv4Addr::new(198, 51, 100, 1),
                },
                Change::Readdressed {
                    index: IfIndex(2),
                    addresses: chosen[0].addresses.clone(),
                    rejoin: Some((Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 7))),
                },
                Change::Readdressed {
                    index: IfIndex(4),
                    addresses: chosen[1].addresses.clone(),
                    rejoin: None,
                },
                Change::New {
                    index: IfIndex(5),
                    addresses: chosen[2].addresses.clone(),
                },
            ]
        );
        // The same set again: nothing.
        let mut same = BTreeMap::new();
        same.insert(IfIndex(5), active(&[[192, 0, 2, 200]], [192, 0, 2, 200]));
        assert_eq!(plan_changes(&same, &chosen[2..]), []);
    }

    #[test]
    fn the_wait_is_bounded_by_the_command_poll() {
        assert_eq!(COMMAND_POLL, Duration::from_millis(50));
        assert_eq!(RESCAN_INTERVAL, Duration::from_secs(5));
    }
}
