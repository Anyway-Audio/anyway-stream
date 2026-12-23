// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! An audio link between two sites: one end calls, the other listens on one
//! UDP port, and audio goes either way or both over that port.
//!
//! The audio is AES67's own: RTP with 16 or 24-bit linear PCM. The link adds
//! what a long line needs: lost packets are asked for again, the delay is
//! measured at the start and then held, and a line that carries too little
//! is said to be so rather than filled. It is not AES67 across the
//! internet: AES67 has a local network and a common clock in view.
//!
//! **Private networks and VPNs only.** The audio is not encrypted yet, so
//! both ends' addresses must be private or a VPN's
//! ([`anyway_link_core::address`]): any other is refused, to call and to be
//! called from, and the socket itself is bound to such an address. The
//! listening end names the addresses that may call. What that stops, and
//! what it doesn't, is in [`anyway_link_core::session`].
//!
//! PTP, announcements and control never cross. The link's socket carries the
//! link's own messages, RTP and RTCP, and drops everything else.
//!
//! The logic is `anyway-link-core`, with no I/O; here are its socket, its
//! threads, and the ring and the clock audio is played from.

mod inbound;
mod outbound;
#[cfg(test)]
mod tests;

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use anyway_link_core::address;
use anyway_link_core::breaker::Breaker;
use anyway_link_core::delay::{CEILING_NS, LOWEST_CEILING_NS, MEASURE_NS};
use anyway_link_core::rtcp;
use anyway_link_core::session::{Event, Link, Takes};
use anyway_link_core::wire::{self, Datagram, Description, Paused, Refusal, Report};
use anyway_link_core::{MS, SECOND};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

pub use anyway_link_core as core;
pub use anyway_link_core::delay::{Choice, Preset};
pub use anyway_link_core::status::{Health, Rate, Situation};
pub use anyway_link_core::wire::{ClockState, Format, Pcm};

use crate::clock::{ClockSource, MediaClock};
use crate::net;
use crate::ptp_service::PtpService;
use crate::ring::RingReader;
use crate::send_session::{fits, PacketSource};
use inbound::{Around, Inbound, Worst};
use outbound::{Outbound, OwnClock, SharedOutbound};

/// The port a link listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 5010;
/// Channels an end receives at most, unless told otherwise.
pub const DEFAULT_TAKES_CHANNELS: u16 = 8;

/// The sample rate that goes with [`LinkConfig::takes_channels`], unless told
/// otherwise.
pub const DEFAULT_TAKES_RATE: u32 = 48_000;

/// The largest datagram a link sends or reads: 1,152 bytes of audio, the
/// RTP header, and room to see that a longer one is longer.
const DATAGRAM_BYTES: usize = 1500;
/// Reports (RTCP) go out this often.
const REPORT_EVERY_NS: i64 = 5 * SECOND;
/// Datagrams read a millisecond, on average, and at once after a quiet time.
/// Strangers' don't count on Linux, where the system drops them before; this
/// bounds what a flood from a forged source, or elsewhere from anyone, costs
/// in processor time.
const READS_A_MS: i64 = 256;
const READS_AT_ONCE: i64 = 1024;
/// How long it counts that there was more to read than that.
const CROWDED_NS: i64 = SECOND;
/// Calls with no answer before that is said.
const CALLS_BEFORE_NO_ANSWER: u32 = 5;

/// What times the audio an end sends, and whether it can play the other
/// end's by common time.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum LinkClock {
    /// This machine's own clock. The other end follows its rate.
    #[default]
    Local,
    /// This site's PTP. When both ends' grandmasters say their time is
    /// traceable, audio plays at its timestamp plus a fixed delay; when not,
    /// each end follows the other's rate.
    Ptp(Arc<PtpService>),
    /// PTP time the host has from elsewhere.
    Host {
        /// The time.
        clock: Arc<dyn ClockSource>,
        /// Whether its grandmaster says that it is traceable, now.
        traceable: Arc<AtomicBool>,
        /// The grandmaster's identity.
        grandmaster: [u8; 8],
    },
}

/// Which end this is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkRole {
    /// Calls the other end.
    Call(SocketAddr),
    /// Listens for calls from these addresses, and from no other: at least
    /// one, at most [`anyway_link_core::session::MAX_ALLOWED`]. A link-local
    /// IPv6 address is one on the network [`LinkConfig::bind`] is on.
    Listen(Vec<IpAddr>),
}

/// The audio an end sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkAudioFormat {
    /// 16 or 24 bits.
    pub pcm: Pcm,
    /// Channels.
    pub channels: u16,
    /// Frames a second.
    pub sample_rate: u32,
    /// Frames in each packet.
    pub frames: u16,
}

/// How a link is made: from [`LinkConfig::new`], then changed field by
/// field.
#[derive(Clone)]
#[non_exhaustive]
pub struct LinkConfig {
    /// This end's name, shown at the other.
    pub name: String,
    /// Which end this is.
    pub role: LinkRole,
    /// The address and port this end's socket is bound to: one of this
    /// machine's own private or VPN addresses, never "any". Port 0 lets the
    /// system pick, for an end that calls.
    pub bind: SocketAddr,
    /// What times the audio sent.
    pub clock: LinkClock,
    /// The delay the other end's audio is played at.
    pub delay: Choice,
    /// The most that delay may be: 2 s, or less on a small device (at least
    /// 500 ms). It settles the memory the link takes.
    pub ceiling_ms: u32,
    /// The most channels taken from the other end. A call that offers more
    /// is refused.
    pub takes_channels: u16,
    /// The sample rate those channels may have; fewer channels may have more
    /// (4 at 96 kHz for 8 at 48). With `ceiling_ms` these settle the memory
    /// received audio takes at the most: 8 MiB unless changed.
    pub takes_rate: u32,
    /// How long the line is measured before audio starts: 10 s. Shorter is
    /// for tests.
    pub measure_ms: u32,
}

impl LinkConfig {
    /// A link called `name`, bound to `bind`, timed by this machine's clock,
    /// with the Normal delay.
    pub fn new(name: impl Into<String>, role: LinkRole, bind: SocketAddr) -> LinkConfig {
        LinkConfig {
            name: name.into(),
            role,
            bind,
            clock: LinkClock::Local,
            delay: Choice::default(),
            ceiling_ms: (CEILING_NS / MS) as u32,
            takes_channels: DEFAULT_TAKES_CHANNELS,
            takes_rate: DEFAULT_TAKES_RATE,
            measure_ms: (MEASURE_NS / MS) as u32,
        }
    }
}

/// Why a link could not be opened.
#[derive(Debug)]
#[non_exhaustive]
pub enum LinkError {
    /// An address a link may not use.
    Address(address::Refused),
    /// The address of everyone on a network, not of one machine.
    Broadcast(IpAddr),
    /// The other end's link-local address is on another network than the one
    /// this end is bound to.
    Zone,
    /// Bound to every address: a link is bound to one.
    AnyAddress,
    /// The two ends' addresses are of different families, or one is this
    /// machine only and the other isn't.
    Families,
    /// A listener that allows nobody, or more than it can.
    Allowed(usize),
    /// Audio a link does not carry.
    Format,
    /// The ceiling is not 500 to 2000 ms, or the fixed delay is above it.
    Ceiling,
    /// The socket.
    Io(io::Error),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Address(why) => write!(f, "{why}"),
            LinkError::Broadcast(address) => write!(
                f,
                "{address} is the broadcast address of a network here, not one machine's"
            ),
            LinkError::Zone => {
                f.write_str("both ends' link-local addresses must be on the same network interface")
            }
            LinkError::AnyAddress => f.write_str(
                "a link listens on one address of this machine, not on all of them: give the \
                 private or VPN address the other end uses",
            ),
            LinkError::Families => {
                f.write_str("both ends of a link need an IPv4 address, or both an IPv6 one")
            }
            LinkError::Allowed(0) => f.write_str(
                "a listening end needs the address of the end that will call: nobody else is \
                 answered",
            ),
            LinkError::Allowed(count) => write!(
                f,
                "{count} addresses allowed to call; the most is {}",
                anyway_link_core::session::MAX_ALLOWED
            ),
            LinkError::Format => write!(
                f,
                "a link carries L16 or L24 in packets of 1 to 20 ms with at most {} bytes of \
                 audio each (8 channels of L24 at 48 kHz in 1 ms)",
                wire::MAX_AUDIO_BYTES
            ),
            LinkError::Ceiling => {
                f.write_str("the longest delay is 500 to 2000 ms, and no less than a fixed delay")
            }
            LinkError::Io(error) => write!(f, "the link's socket: {error}"),
        }
    }
}

impl std::error::Error for LinkError {}

impl From<address::Refused> for LinkError {
    fn from(why: address::Refused) -> LinkError {
        LinkError::Address(why)
    }
}

impl From<io::Error> for LinkError {
    fn from(error: io::Error) -> LinkError {
        LinkError::Io(error)
    }
}

/// What a host plays the other end's audio from. A new one is made when the
/// other end comes with another format ([`LinkSession::audio`]).
#[derive(Clone)]
#[non_exhaustive]
pub struct LinkAudio {
    /// The audio's format.
    pub format: Format,
    /// The audio, by its timestamps.
    pub reader: RingReader,
    /// The time to play it by, the link's delay taken off already: a frame
    /// is here, or was not repaired, when this clock reaches its timestamp.
    /// A player adds only what its own card needs. Gives no time until the
    /// line has been measured.
    pub clock: Arc<dyn ClockSource>,
    /// Reads that clock as timestamps.
    pub media: MediaClock,
    /// Counts these, so that a new one is known.
    pub generation: u64,
}

/// A link's figures, ten times a second.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct LinkStatus {
    /// What it is doing. `None` only before the first look.
    pub situation: Option<Situation>,
    /// The other end's name, once it was heard.
    pub far_name: Arc<str>,
    /// Where its packets come from and go to.
    pub path: Option<SocketAddr>,
    /// What times the other end's audio, by its own word.
    pub far_clock: ClockState,
    /// The round trip, in nanoseconds.
    pub round_trip_ns: Option<i64>,
    /// The delay the other end's audio is played at, in nanoseconds, once
    /// chosen; and what it is growing to, while it is.
    pub delay_ns: Option<i64>,
    /// See `delay_ns`.
    pub growing_to_ns: Option<i64>,
    /// How much of the delay the latest packet of the last second or two left
    /// over, in nanoseconds: what is left before audio is missing. Below
    /// zero, it came too late.
    pub margin_ns: Option<i64>,
    /// The longest one of this end's own threads was held up in the last
    /// second or two, in nanoseconds: by this machine, not by the line.
    pub held_up_ns: i64,
    /// Times the delay grew.
    pub raises: u32,
    /// Audio comes later than the longest delay, or than a fixed one.
    pub beyond_delay: bool,
    /// Played by common time rather than by the other end's rate.
    pub common_time: bool,
    /// The other end says its time is traceable, and it runs away from
    /// ours: not believed.
    pub far_clock_distrusted: bool,
    /// How much faster the other end's clock runs than this machine's.
    pub far_ppm: Option<f64>,
    /// How the received audio is doing.
    pub health: Option<Health>,
    /// Packets of audio that came, copies included.
    pub arrived: u64,
    /// Packets lost on the way here.
    pub lost: u64,
    /// Of those, the ones a copy brought back in time.
    pub repaired: u64,
    /// Breaks in the received audio: as the player heard them if it says
    /// what it read ([`RingReader::mark_played`]; `anyway-stream-audio`'s
    /// players do), else by when each frame was due.
    pub dropouts: u64,
    /// Packets asked for, each counted once.
    pub asked: u64,
    /// Times the other end's stream began again.
    pub restarts: u32,
    /// Packets sent, copies included.
    pub sent: u64,
    /// Of those, copies.
    pub copies: u64,
    /// Requests not answered because copies had taken their quarter.
    pub copies_refused: u64,
    /// Packets the system refused to send.
    pub failed: u64,
    /// Packets lost on the way there, as the other end counts.
    pub far_lost: u64,
    /// Breaks in the audio there, as it counts.
    pub far_dropouts: u64,
    /// The delay it plays at, in milliseconds.
    pub far_delay_ms: u16,
    /// Datagrams from addresses not allowed: none answered. On Linux the
    /// system drops and counts them.
    pub strangers: u64,
    /// Datagrams the system dropped, as far as it says, while more came than
    /// this end reads (see `crowded`): from an allowed address, or one that
    /// is forged. The link's own packets may be among them.
    pub unread: u64,
    /// More comes to this end's port than it reads: a flood that seems to
    /// come from an allowed address, or, on other systems than Linux, from
    /// anywhere.
    pub crowded: bool,
    /// Datagrams that were nothing a link carries, or not this link's audio.
    pub dropped: u64,
    /// Timed by PTP, and there is no PTP time yet: nothing is sent.
    pub waits_for_ptp: bool,
    /// Whether the sending thread runs at real-time priority; `None` when
    /// this end sends nothing.
    pub realtime: Option<bool>,
}

struct Shared {
    status: Mutex<LinkStatus>,
    audio: Mutex<Option<LinkAudio>>,
    generation: AtomicU64,
    stop: AtomicBool,
}

fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A running link. Dropping it says goodbye and stops it.
pub struct LinkSession {
    shared: Arc<Shared>,
    local: SocketAddr,
    threads: Vec<JoinHandle<()>>,
}

fn random() -> u64 {
    getrandom::u64().expect("the system gave random numbers when the link was opened")
}

fn is_loopback(address: IpAddr) -> bool {
    address::canonical(address).is_loopback()
}

/// The broadcast addresses of this machine's networks.
fn broadcasts() -> Vec<IpAddr> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    all.iter()
        .filter_map(|interface| match &interface.addr {
            if_addrs::IfAddr::V4(v4) if v4.prefixlen < 31 => {
                let last = u32::from(v4.ip) | !u32::from(v4.netmask);
                Some(IpAddr::V4(last.into()))
            }
            _ => None,
        })
        .collect()
}

/// Checks every address of a link, and gives the other end's: for a
/// link-local IPv6 one, on the network this end is bound to.
fn check_addresses(config: &LinkConfig) -> Result<Vec<SocketAddr>, LinkError> {
    if config.bind.ip().is_unspecified() {
        return Err(LinkError::AnyAddress);
    }
    address::Host::of(config.bind)?;
    let zone = match config.bind {
        SocketAddr::V6(v6) => v6.scope_id(),
        SocketAddr::V4(_) => 0,
    };
    let mut peers = match &config.role {
        LinkRole::Call(to) => vec![*to],
        LinkRole::Listen(from) => {
            if from.is_empty() || from.len() > anyway_link_core::session::MAX_ALLOWED {
                return Err(LinkError::Allowed(from.len()));
            }
            from.iter().map(|&ip| SocketAddr::new(ip, 0)).collect()
        }
    };
    let broadcasts = broadcasts();
    for peer in &mut peers {
        let kind = address::check(peer.ip())?;
        if peer.is_ipv4() != config.bind.is_ipv4()
            || is_loopback(peer.ip()) != is_loopback(config.bind.ip())
        {
            return Err(LinkError::Families);
        }
        if broadcasts.contains(&peer.ip()) {
            return Err(LinkError::Broadcast(peer.ip()));
        }
        if let (SocketAddr::V6(v6), address::Kind::LinkLocal) = (&mut *peer, kind) {
            if zone == 0 || !(v6.scope_id() == 0 || v6.scope_id() == zone) {
                return Err(LinkError::Zone);
            }
            v6.set_scope_id(zone);
        }
    }
    Ok(peers)
}

fn open_socket(bind: SocketAddr) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    net::ignore_port_unreachable(&socket);
    if bind.is_ipv6() {
        socket.set_only_v6(true)?;
    } else {
        // Best effort, as for any stream: most lines clear it anyway.
        let _ = net::dscp_marking_warning(net::DSCP_MEDIA, |tos| socket.set_tos_v4(tos));
    }
    // Room for the burst after a break; the system may give less.
    let _ = socket.set_recv_buffer_size(1 << 20);
    socket.bind(&SockAddr::from(bind))?;
    socket.set_nonblocking(true)?;
    let socket = UdpSocket::from(socket);
    net::enable_rx_timestamps(&socket);
    Ok(socket)
}

impl LinkSession {
    /// Opens the link: its socket, its memory and its threads. `sends` is
    /// the audio this end sends, if it sends any.
    pub fn open(
        config: LinkConfig,
        sends: Option<(LinkAudioFormat, Box<dyn PacketSource + Send>)>,
    ) -> Result<LinkSession, LinkError> {
        let peers = check_addresses(&config)?;
        let ceiling_ns = config.ceiling_ms as i64 * MS;
        if !(LOWEST_CEILING_NS..=CEILING_NS).contains(&ceiling_ns)
            || matches!(config.delay, Choice::Fixed(delay) if delay > ceiling_ns)
        {
            return Err(LinkError::Ceiling);
        }
        // Asked once here, where a failure can still be told.
        let seed = getrandom::u64().map_err(io::Error::other)?;

        let (format, source) = match sends {
            Some((audio, source)) => {
                let format = Format::new(
                    audio.pcm,
                    audio.channels,
                    audio.sample_rate,
                    audio.frames,
                    inbound::encoding(audio.pcm).default_payload_type(),
                    (seed as u32).max(1),
                );
                let channels = usize::from(audio.channels);
                if !format.is_valid() || !fits(&*source, audio.sample_rate, channels) {
                    return Err(LinkError::Format);
                }
                (Some(format), Some(source))
            }
            None => (None, None),
        };
        let clock = Arc::new(OwnClock::new(config.clock.clone()));
        let mut ours = Description::new(&config.name);
        ours.sends = format;
        ours.clock = clock.state();
        let takes = Takes::new(config.takes_channels, config.takes_rate);
        let link = match &config.role {
            LinkRole::Call(_) => Link::call(peers[0], ours, takes, &mut random)?,
            LinkRole::Listen(_) => Link::listen(&peers, ours, takes, &mut random)?,
        };
        let socket = Arc::new(open_socket(config.bind)?);
        // Strangers are dropped by the system where it can: they then take
        // neither this end's time nor the room of the link's own packets.
        // Where it can't, the link looks for itself, as it always does.
        let allowed: Vec<IpAddr> = peers.iter().map(SocketAddr::ip).collect();
        net::drop_other_sources(&socket, &allowed);
        let local = socket.local_addr()?;
        let shared = Arc::new(Shared {
            status: Mutex::new(LinkStatus::default()),
            audio: Mutex::new(None),
            generation: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let mut session = LinkSession {
            shared: shared.clone(),
            local,
            threads: Vec::new(),
        };
        let outbound: Option<SharedOutbound> =
            format.map(|format| Arc::new(Outbound::new(format, ceiling_ns)));
        if let (Some(outbound), Some(mut source)) = (outbound.clone(), source) {
            let (socket, shared, clock) = (socket.clone(), shared.clone(), clock.clone());
            let first_sequence = (seed >> 32) as u16;
            let packet_ns = outbound.format.packet_ns() as u64;
            session.threads.push(
                std::thread::Builder::new()
                    .name("anyway-link-send".into())
                    .spawn(move || {
                        // It takes nothing from the network.
                        let realtime =
                            crate::realtime::promote_current_thread(packet_ns, packet_ns / 10);
                        recover(&shared.status).realtime = Some(realtime);
                        outbound.run(&socket, &clock, &mut *source, first_sequence, &shared.stop);
                    })?,
            );
        }
        let far_port = match &config.role {
            LinkRole::Call(to) => to.port(),
            LinkRole::Listen(_) => local.port(),
        };
        let (maker, thread) = Maker::start(
            shared.clone(),
            config.delay,
            ceiling_ns,
            config.measure_ms as i64 * MS,
        )?;
        session.threads.push(thread);
        let engine = Engine {
            link,
            clock,
            outbound,
            inbound: None,
            maker,
            wanted: None,
            reads: Reads::new(net::local_now_ns()),
            breaker: Breaker::new(),
            far_port,
            refused: None,
            raises: 0,
            far_paused: false,
            dropped: 0,
            dropped_by_system: 0,
            held_up: Worst::new(),
            waited: Duration::ZERO,
            filtered: 0,
            unread: 0,
            next_report_ns: 0,
            next_status_ns: 0,
            reported: (0, 0),
            shared: shared.clone(),
        };
        session.threads.push(
            std::thread::Builder::new()
                .name("anyway-link".into())
                // At ordinary priority: it reads what anyone may send, and
                // the delay covers its being late.
                .spawn(move || engine.run(&socket, &shared.stop))?,
        );
        Ok(session)
    }

    /// The address and port the link is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Its figures.
    pub fn status(&self) -> LinkStatus {
        recover(&self.shared.status).clone()
    }

    /// The other end's audio, once it was heard that it sends some. It stays
    /// when the link breaks, and is the same when the other end comes back
    /// with the same format.
    pub fn audio(&self) -> Option<LinkAudio> {
        recover(&self.shared.audio).clone()
    }

    /// Whether the link's threads still run: they end only when it is
    /// dropped, unless one failed.
    pub fn is_running(&self) -> bool {
        self.threads.iter().all(|thread| !thread.is_finished())
    }
}

impl Drop for LinkSession {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// How many datagrams may be read now.
struct Reads {
    left: i64,
    /// The millisecond the last ones were given for.
    given_ms: i64,
    /// When they last ran out.
    ran_out_ns: Option<i64>,
}

impl Reads {
    fn new(now_ns: i64) -> Reads {
        Reads {
            left: READS_AT_ONCE,
            given_ms: now_ns / MS,
            ran_out_ns: None,
        }
    }

    /// Whether more came lately than is read.
    fn crowded(&self, now_ns: i64) -> bool {
        self.ran_out_ns
            .is_some_and(|then| now_ns - then < CROWDED_NS)
    }

    fn give(&mut self, now_ns: i64) {
        let now_ms = now_ns / MS;
        let passed = (now_ms - self.given_ms).clamp(0, READS_AT_ONCE);
        self.given_ms = now_ms;
        self.left = (self.left + passed * READS_A_MS).min(READS_AT_ONCE);
    }

    fn take(&mut self) -> bool {
        self.left -= (self.left > 0) as i64;
        self.left > 0
    }
}

/// Takes the memory for received audio, and gives it back, on a thread of
/// its own: neither is done on the one that reads the network.
struct Maker {
    ask: SyncSender<(Option<Format>, Option<Inbound>)>,
    made: Receiver<Inbound>,
}

impl Maker {
    fn start(
        shared: Arc<Shared>,
        choice: Choice,
        ceiling_ns: i64,
        measure_ns: i64,
    ) -> io::Result<(Maker, JoinHandle<()>)> {
        let (ask, asked) = sync_channel::<(Option<Format>, Option<Inbound>)>(4);
        let (give, made) = sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("anyway-link-mem".into())
            .spawn(move || {
                // Ends when the link's thread has: its side is dropped.
                while let Ok((format, old)) = asked.recv() {
                    *recover(&shared.audio) = None;
                    drop(old);
                    let Some(format) = format else {
                        continue;
                    };
                    let inbound = Inbound::new(format, choice, ceiling_ns, measure_ns);
                    let generation = shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
                    *recover(&shared.audio) = Some(LinkAudio {
                        format,
                        reader: inbound.reader(),
                        clock: inbound.played(),
                        media: MediaClock {
                            sample_rate: format.sample_rate,
                            offset: 0,
                        },
                        generation,
                    });
                    if give.send(inbound).is_err() {
                        return;
                    }
                }
            })?;
        Ok((Maker { ask, made }, thread))
    }
}

/// Everything the link's own thread holds.
struct Engine {
    link: Link,
    clock: Arc<OwnClock>,
    outbound: Option<SharedOutbound>,
    inbound: Option<Inbound>,
    maker: Maker,
    /// The format memory was asked for, until it is here.
    wanted: Option<Format>,
    reads: Reads,
    breaker: Breaker,
    far_port: u16,
    refused: Option<Refusal>,
    raises: u32,
    /// The far end is paused for want of bandwidth, as last told.
    far_paused: bool,
    dropped: u64,
    /// The system's count of drops as last read, and how they are shared out:
    /// see [`LinkStatus::strangers`] and [`LinkStatus::unread`].
    dropped_by_system: u32,
    held_up: Worst,
    /// The longest the last wait for a packet might be.
    waited: Duration,
    filtered: u64,
    unread: u64,
    next_report_ns: i64,
    next_status_ns: i64,
    /// Lost and arrived at the last RTCP report.
    reported: (u64, u32),
    shared: Arc<Shared>,
}

/// Whether two formats differ in nothing but the source number.
fn same_audio(one: &Format, other: &Format) -> bool {
    let mut one = *one;
    one.ssrc = other.ssrc;
    one == *other
}

impl Engine {
    fn run(mut self, socket: &UdpSocket, stop: &AtomicBool) {
        let mut buffer = [0u8; DATAGRAM_BYTES];
        let mut round = net::local_now_ns();
        while !stop.load(Ordering::Relaxed) {
            let wait = match self.link.path() {
                Some(_) => Duration::from_millis(2),
                None => Duration::from_millis(20),
            };
            // What it took beyond the wait was not its own to take.
            let now = net::local_now_ns();
            self.held_up
                .note(now, now - round - self.waited.as_nanos() as i64);
            round = now;
            self.waited = wait;
            // With nothing left to read this millisecond, what waits waits,
            // or is dropped by the system.
            if self.reads.left == 0 {
                std::thread::sleep(Duration::from_millis(1));
            } else if net::wait_readable(&[socket], wait).is_err() {
                std::thread::sleep(wait);
            }
            self.reads.give(net::local_now_ns());
            loop {
                match net::recv_from_any(socket, &mut buffer) {
                    Ok((received, Some(from))) => {
                        self.datagram(received.arrival_ns, from, &buffer[..received.length]);
                    }
                    Ok((_, None)) => self.dropped += 1,
                    Err(error) if net::is_datagram_error(&error) => self.dropped += 1,
                    Err(_) => break,
                }
                if !self.reads.take() {
                    self.reads.ran_out_ns = Some(net::local_now_ns());
                    break;
                }
            }
            self.tick(net::local_now_ns(), socket, &mut buffer);
        }
        if let Some((length, to)) = self.link.leave(&mut buffer) {
            // Three times: nobody answers a goodbye.
            for _ in 0..3 {
                let _ = socket.send_to(&buffer[..length], to);
            }
        }
    }

    fn datagram(&mut self, now_ns: i64, from: SocketAddr, datagram: &[u8]) {
        match wire::classify(datagram) {
            Datagram::Link => {
                if let Some(event) = self.link.receive(now_ns, from, datagram, &mut random) {
                    self.event(now_ns, event);
                }
            }
            Datagram::Rtp if Some(from) == self.link.path() => {
                let round_trip = self.link.round_trip_ns();
                match &mut self.inbound {
                    Some(inbound) => {
                        use anyway_link_core::delay::Change;
                        if let Some(Change::Growing(_) | Change::Stepped(_)) =
                            inbound.packet(datagram, now_ns, round_trip)
                        {
                            self.raises += 1;
                        }
                    }
                    None => self.dropped += 1,
                }
            }
            Datagram::Rtcp if Some(from) == self.link.path() => {
                let far = self.far_source();
                if let Some(outbound) = &self.outbound {
                    rtcp::read_nacks(datagram, far, outbound.format.ssrc, |sequence| {
                        outbound.request(now_ns, sequence)
                    });
                }
            }
            Datagram::Other => self.dropped += 1,
            // Not from the link's present path. Counted as a stranger's if
            // it is one.
            kind => {
                if !self.link.allows(from) {
                    return;
                }
                self.dropped += 1;
                // This link's audio, from an address its path may have moved
                // to.
                let source = self.inbound.as_ref().map(|inbound| inbound.format().ssrc);
                let is_ours = source
                    .is_some_and(|ssrc| datagram.get(8..12) == Some(ssrc.to_be_bytes().as_slice()));
                if kind == Datagram::Rtp && is_ours {
                    self.link.heard_elsewhere(now_ns, from, &mut random);
                }
            }
        }
    }

    /// The far end's source number: 0 when it sends no audio.
    fn far_source(&self) -> u32 {
        let sends = self.link.far().and_then(|far| far.sends);
        sends.map_or(0, |format| format.ssrc)
    }

    fn event(&mut self, now_ns: i64, event: Event) {
        match event {
            Event::Up => {
                self.refused = None;
                if self.breaker.resting().is_none() {
                    self.breaker.reset();
                }
                let far = self.link.far().cloned().unwrap_or_default();
                recover(&self.shared.status).far_name = far.name.as_str().into();
                self.receive_as(far.sends);
            }
            Event::State => {
                let paused = self
                    .link
                    .far_state()
                    .is_some_and(|state| state.paused == Paused::Bandwidth);
                if paused != self.far_paused {
                    self.far_paused = paused;
                    if let Some(inbound) = &mut self.inbound {
                        // At the pause, and again for what was still queued
                        // then.
                        inbound.line_was_full(now_ns);
                    }
                }
                let report = self.link.far_state().map(|state| state.report);
                if let (Some(outbound), Some(far)) = (&self.outbound, report) {
                    let sent = outbound.sent.load(Ordering::Relaxed);
                    self.breaker.report(now_ns, sent, far.arrived, far.crowded);
                }
            }
            Event::Refused(why) => self.refused = Some(why),
            _ => {}
        }
    }

    /// Makes ready for the audio the far end sends. The memory, if the format
    /// is new, is taken elsewhere ([`Maker`]); audio is dropped until it is
    /// here.
    fn receive_as(&mut self, sends: Option<Format>) {
        if let (Some(format), Some(inbound)) = (sends, &mut self.inbound) {
            if same_audio(&format, inbound.format()) {
                inbound.new_source(format.ssrc);
                self.wanted = None;
                return;
            }
        }
        if let (Some(format), Some(wanted)) = (&sends, &mut self.wanted) {
            if same_audio(format, wanted) {
                *wanted = *format;
                return;
            }
        }
        let old = self.inbound.take();
        self.wanted = sends;
        // Full only when the far end came with four formats in the time one
        // takes to be made: then it calls again.
        if self.maker.ask.try_send((sends, old)).is_err() {
            self.wanted = None;
        }
    }

    /// Takes over the memory asked for, once it is here.
    fn take_made(&mut self) {
        let Ok(mut made) = self.maker.made.try_recv() else {
            return;
        };
        match self.wanted {
            Some(wanted) if same_audio(&wanted, made.format()) => {
                made.new_source(wanted.ssrc);
                self.inbound = Some(made);
                self.wanted = None;
            }
            // The far end came with another format since.
            _ => {
                let _ = self.maker.ask.try_send((None, Some(made)));
            }
        }
    }

    fn tick(&mut self, now_ns: i64, socket: &UdpSocket, buffer: &mut [u8]) {
        if let Some(event) = self.link.tick(now_ns, &mut random) {
            self.event(now_ns, event);
        }
        self.take_made();
        let far_state = self.link.far_state().copied();
        let far_sending = far_state.is_some_and(|state| state.paused == Paused::No);

        // What to ask for, and what was not heard.
        let mut wanted = [0u16; 256];
        let round_trip = self.link.round_trip_ns();
        if let Some(inbound) = &mut self.inbound {
            let around = Around {
                round_trip,
                ours: self.clock.ours(),
                far_traceable: far_state.is_some_and(|state| state.clock.traceable),
                far_sending,
            };
            let count = inbound.tick(now_ns, &around, &mut wanted);
            let (media, path) = (inbound.format().ssrc, self.link.path());
            let own = self.outbound.as_ref().map_or(0, |out| out.format.ssrc);
            let mut rest = &wanted[..count];
            while let (false, Some(path)) = (rest.is_empty(), path) {
                let (length, taken) = rtcp::write_nack(own, media, rest, buffer);
                let _ = socket.send_to(&buffer[..length], path);
                rest = &rest[taken..];
            }
        }

        // What this end sends, and whether.
        let mut paused = Paused::No;
        if let Some(outbound) = &self.outbound {
            let may = self.breaker.may_send(now_ns);
            if !may {
                paused = Paused::Bandwidth;
            } else if !self.clock.has_time() && outbound.sent.load(Ordering::Relaxed) == 0 {
                paused = Paused::NoTime;
            }
            outbound.send_to(self.link.path().filter(|_| may));
            // None before the round trip is known: how often a packet may be
            // sent again follows from it.
            if let Some((trip, varies)) = round_trip {
                outbound.send_copies(now_ns, trip + varies, socket, buffer);
            }
        }
        self.link.set_clock(self.clock.state());
        self.link.set_state(paused, self.report(now_ns));
        while let Some((length, to)) = self.link.poll(now_ns, buffer, &mut random) {
            let _ = socket.send_to(&buffer[..length], to);
        }
        if now_ns >= self.next_report_ns {
            self.next_report_ns = now_ns + REPORT_EVERY_NS;
            self.send_rtcp(socket, buffer);
        }
        if now_ns >= self.next_status_ns {
            self.next_status_ns = now_ns + 100 * MS;
            self.tell(now_ns, net::dropped_at(socket).unwrap_or(0));
        }
    }

    fn report(&self, now_ns: i64) -> Report {
        let mut report = Report::default();
        report.crowded = self.reads.crowded(now_ns);
        if let Some(inbound) = &self.inbound {
            let counts = inbound.counts();
            report.arrived = inbound.arrived();
            report.lost = counts.lost as u32;
            report.repaired = counts.repaired as u32;
            report.dropouts = counts.dropouts as u32;
            report.delay_ms = inbound
                .delay_ns(now_ns)
                .map_or(0, |delay| (delay / MS) as u16);
        }
        report
    }

    fn send_rtcp(&mut self, socket: &UdpSocket, buffer: &mut [u8]) {
        let Some(path) = self.link.path() else {
            return;
        };
        let sent = self.outbound.as_ref().map(|outbound| {
            let (timestamp, packets, bytes) = outbound.figures();
            // NTP's seconds count from 1900.
            let since = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let fraction = ((since.subsec_nanos() as u64) << 32) / 1_000_000_000;
            let ntp = (since.as_secs() + 2_208_988_800) << 32 | fraction;
            rtcp::Sent::new(ntp, timestamp, packets, bytes)
        });
        let heard = self.inbound.as_ref().map(|inbound| {
            let (lost, arrived) = (inbound.counts().lost, inbound.arrived());
            let new_lost = lost.saturating_sub(self.reported.0);
            let new_arrived = arrived.wrapping_sub(self.reported.1) as u64;
            self.reported = (lost, arrived);
            let share = (256 * new_lost / (new_lost + new_arrived).max(1)).min(255);
            rtcp::Heard::new(
                inbound.format().ssrc,
                share as u8,
                lost.min(u32::MAX as u64) as u32,
                inbound.highest_sequence(),
                inbound.jitter(),
            )
        });
        let from = self.outbound.as_ref().map_or(0, |out| out.format.ssrc);
        let length = rtcp::write_report(from, sent.as_ref(), heard.as_ref(), b"anyway", buffer);
        let _ = socket.send_to(&buffer[..length], path);
    }

    fn situation(&mut self, now_ns: i64) -> Situation {
        if self.link.path().is_none() {
            return match (self.refused, self.link.calls()) {
                (Some(why), _) => Situation::Refused(why),
                (_, None) => Situation::Waiting,
                (_, Some(calls)) if calls > CALLS_BEFORE_NO_ANSWER => Situation::NoAnswer {
                    port: self.far_port,
                },
                _ => Situation::Calling,
            };
        }
        let silent = self.link.silent_ns(now_ns).unwrap_or(0);
        if silent >= 2 * SECOND {
            return Situation::Silent {
                seconds: (silent / SECOND) as u32,
            };
        }
        if let (Some((until, arrived)), Some(outbound)) = (self.breaker.resting(), &self.outbound) {
            return Situation::LineTooSlow {
                needs: outbound.format.bits_per_second(),
                arrived,
                again_s: ((until - now_ns).max(0) / SECOND) as u32,
            };
        }
        let paused = self.link.far_state().map(|state| state.paused);
        if let (Some(Paused::Bandwidth), Some(inbound)) = (paused, &self.inbound) {
            return Situation::FarLineTooSlow {
                needs: inbound.format().bits_per_second(),
            };
        }
        if paused == Some(Paused::NoTime) && self.inbound.is_some() {
            return Situation::FarHasNoTime;
        }
        match &self.inbound {
            Some(inbound) if inbound.delay_ns(now_ns).is_none() => Situation::Measuring,
            None if self.wanted.is_some() => Situation::Measuring,
            _ => Situation::Up,
        }
    }

    fn tell(&mut self, now_ns: i64, dropped_by_system: u32) {
        let situation = self.situation(now_ns);
        if let Some(outbound) = &self.outbound {
            self.held_up.note(now_ns, outbound.take_late_ns());
        }
        let mut status = recover(&self.shared.status);
        status.situation = Some(situation);
        status.path = self.link.path();
        status.round_trip_ns = self.link.round_trip_ns().map(|(trip, _)| trip);
        // The system gives one count for what its filter dropped and what it
        // had no room for. Room runs out when more comes than is read.
        let new = u64::from(dropped_by_system.wrapping_sub(self.dropped_by_system));
        self.dropped_by_system = dropped_by_system;
        if self.reads.crowded(now_ns) {
            self.unread += new;
        } else {
            self.filtered += new;
        }
        status.strangers = self.link.strangers() + self.filtered;
        status.unread = self.unread;
        status.crowded = self.reads.crowded(now_ns);
        status.dropped = self.dropped;
        status.raises = self.raises;
        status.held_up_ns = self.held_up.read(now_ns).unwrap_or(0).max(0);
        status.waits_for_ptp =
            self.outbound.is_some() && !self.clock.has_time() && status.sent == 0;
        if let Some(state) = self.link.far_state() {
            status.far_clock = state.clock;
            status.far_lost = state.report.lost as u64;
            status.far_dropouts = state.report.dropouts as u64;
            status.far_delay_ms = state.report.delay_ms;
        }
        if let Some(outbound) = &self.outbound {
            status.sent = outbound.sent.load(Ordering::Relaxed) as u64;
            status.copies = outbound.copies.load(Ordering::Relaxed);
            status.failed = outbound.failed.load(Ordering::Relaxed);
            status.copies_refused = outbound.dropped_requests();
        }
        if let Some(inbound) = &self.inbound {
            let counts = inbound.counts();
            status.delay_ns = inbound.delay_ns(now_ns);
            status.growing_to_ns = inbound.growing_to(now_ns);
            status.margin_ns = inbound.margin_ns(now_ns);
            status.beyond_delay = inbound.is_beyond();
            status.common_time = inbound.on_common_time();
            status.far_clock_distrusted = inbound.is_distrusted();
            status.far_ppm = inbound.far_ppm();
            status.health = Some(inbound.health(now_ns));
            status.arrived = inbound.arrived() as u64;
            status.lost = counts.lost;
            status.repaired = counts.repaired;
            status.dropouts = counts.dropouts;
            status.asked = counts.asked;
            status.restarts = inbound.restarts();
            status.dropped += inbound.refused();
        }
    }
}
