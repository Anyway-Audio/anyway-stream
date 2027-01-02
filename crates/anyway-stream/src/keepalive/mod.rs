// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whether the receiver of a unicast stream is still there (AES67-2023
//! clause 6.3): a sender stops within 60 s when its receiver is gone, looks
//! for it from then on, and goes on by itself when it is back.
//!
//! What counts as a sign, strongest first:
//!
//! * a **receiver report** (RTCP, RFC 3550 section 6) that names one of the
//!   sender's own reports, so that nobody who has not seen that report can
//!   write it. This crate's receivers send them
//!   ([`crate::receive_session::ReceiveOptions::no_reports`]), and a goodbye
//!   as they close. That ends this receiver, not the stream for another
//!   that has the port by then;
//! * **"port unreachable"** from the receiver's machine, for 30 s without a
//!   report: nothing receives there. That none comes says nothing: a machine
//!   sends about one a second for all its ports together;
//! * an **answered ping**, with 16 random bytes: the machine is there. That
//!   is all other makers' receivers are asked for;
//! * the system's own **ARP table**, on the own network (Linux): an address
//!   nobody has is gone, whatever was heard before.
//!
//! No answer is needed to go on: a firewall that drops them all looks the
//! same as a device that is not there. A receiver never heard is sent the
//! stream with a standing warning ([`KeepAliveState::Unheard`]), and only
//! [`KeepAlive::Strict`] stops it. One that *was* heard is stopped once
//! nothing at all is heard of its machine any more.
//!
//! While stopped, a report and a ping go out every 2 s. A receiver that
//! reports has the stream back at once. For one that does not, silent
//! packets look whether its port is open, 3.5 s long, while its machine
//! answers pings; they end at the first refusal. All of it goes to the
//! receiver only: nothing that comes in makes anything go anywhere else.
//! The whole of the rules is at the top of `keepalive/judge.rs`.
//!
//! None of it is authentication. Whoever can read the traffic between the
//! two machines can forge any sign.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
#[cfg(not(windows))]
use std::sync::atomic::AtomicU16;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::net::{self, local_now_ns};
use crate::proto::rtcp::{Compound, Outgoing, SenderInfo, MAX_BYTES};
use crate::ring::Snapshot;

pub(crate) mod group;
mod judge;
pub(crate) mod reporter;
mod signs;

use judge::{Judge, Machine, Sending, ASK_NS};
use signs::{Neighbours, Ping, Refusals};

/// What a sender does about a unicast receiver that is gone, for
/// [`crate::send_session::SendConfig::keep_alive`]. A multicast stream has
/// none of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeepAlive {
    /// Nothing is watched, no report and no ping sent.
    Off,
    /// The receiver is watched and its state told; the stream never stops.
    /// The default: a program that does not look at the state would only
    /// see its stream fall silent.
    #[default]
    Watch,
    /// The stream stops when a receiver that was heard is gone. One never
    /// heard is sent to, with a warning (`aes67.unicast-keepalive` in
    /// `docs/conformance`). For a program that shows
    /// [`crate::send_session::SendSession::keep_alive`]; `anyway send` asks
    /// for it.
    Stop,
    /// As [`KeepAlive::Stop`], and a receiver that gives no sign of life
    /// is taken to be gone too, within 60 s, as AES67-2023 6.3 has it.
    Strict,
}

/// Why a stream was stopped ([`KeepAliveState::Stopped`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StopReason {
    /// The receiver was heard, and nothing has been for 45 s, not of its
    /// machine either.
    Silent,
    /// It said goodbye, and no other receives on the port.
    Goodbye,
    /// Its machine is there, and says that nothing receives on the port.
    Refused,
    /// Nobody on the network has its address.
    Absent,
    /// It never gave a sign of life ([`KeepAlive::Strict`] only).
    NeverHeard,
}

/// What a sender knows of its receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeepAliveState {
    /// Sending; nothing heard yet, and it is too early to say more.
    Listening,
    /// Sending; the receiver reports.
    Reporting,
    /// Sending; the receiver's machine answers pings, and nothing says
    /// whether the stream is received (another maker's, as a rule).
    MachineOnly,
    /// Sending, and nothing is heard from the receiver: it may be behind a
    /// firewall, or not there.
    Unheard,
    /// Not sending, but asking for the receiver every 2 s.
    Stopped(StopReason),
}

impl KeepAliveState {
    fn word(self) -> u64 {
        match self {
            KeepAliveState::Listening => 0,
            KeepAliveState::Reporting => 1,
            KeepAliveState::MachineOnly => 2,
            KeepAliveState::Unheard => 3,
            KeepAliveState::Stopped(why) => {
                4 + match why {
                    StopReason::Silent => 0,
                    StopReason::Goodbye => 1,
                    StopReason::Refused => 2,
                    StopReason::Absent => 3,
                    StopReason::NeverHeard => 4,
                }
            }
        }
    }

    fn from_word(word: u64) -> KeepAliveState {
        match word {
            1 => KeepAliveState::Reporting,
            2 => KeepAliveState::MachineOnly,
            3 => KeepAliveState::Unheard,
            4 => KeepAliveState::Stopped(StopReason::Silent),
            5 => KeepAliveState::Stopped(StopReason::Goodbye),
            6 => KeepAliveState::Stopped(StopReason::Refused),
            7 => KeepAliveState::Stopped(StopReason::Absent),
            8 => KeepAliveState::Stopped(StopReason::NeverHeard),
            _ => KeepAliveState::Listening,
        }
    }

    /// Whether the stream is stopped.
    pub fn is_stopped(self) -> bool {
        matches!(self, KeepAliveState::Stopped(_))
    }

    /// The state in words, for a stream sent to `receiver`. What a stopped
    /// one waits for: [`KeepAliveStatus::describe`].
    pub fn describe(self, receiver: Ipv4Addr) -> String {
        match self {
            KeepAliveState::Listening => format!("listening for the receiver at {receiver}"),
            KeepAliveState::Reporting => format!("the receiver at {receiver} reports"),
            KeepAliveState::MachineOnly => {
                format!("the machine at {receiver} answers; its receiver sends no reports")
            }
            KeepAliveState::Unheard => format!(
                "Nothing heard from the receiver at {receiver}: it may be behind a firewall, or \
                 not there. The stream is sent all the same"
            ),
            KeepAliveState::Stopped(why) => {
                let why = match why {
                    StopReason::Silent => {
                        format!("the receiver at {receiver} is not heard any more")
                    }
                    StopReason::Goodbye => format!("the receiver at {receiver} said goodbye"),
                    StopReason::Refused => {
                        format!("nothing receives on that port at {receiver}")
                    }
                    StopReason::Absent => {
                        format!("nobody on the network has the address {receiver}")
                    }
                    StopReason::NeverHeard => {
                        format!("nothing was ever heard from the receiver at {receiver}")
                    }
                };
                format!("stopped: {why}")
            }
        }
    }
}

/// What the keep-alive of one leg says ([`KeepAliveReader::status`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeepAliveStatus {
    /// What is known of the receiver, and whether the stream is sent.
    pub state: KeepAliveState,
    /// When it last gave a sign of life, by [`net::local_now_ns`]'s clock.
    pub last_sign_ns: Option<i64>,
    /// How often the stream was stopped.
    pub stops: u64,
    /// Whether this machine may ping: `false` when the system refuses it
    /// (Linux: `net.ipv4.ping_group_range`), so that only a receiver that
    /// reports is ever heard.
    pub can_ping: bool,
    /// While stopped: when the receiver's port is looked at next, by
    /// [`net::local_now_ns`]'s clock, after the stream went on and the port
    /// was refused again; `None` when there is no such wait.
    pub next_look_ns: Option<i64>,
}

impl KeepAliveStatus {
    /// The state in words, for a stream sent to `receiver`; for a stopped
    /// one, with what it waits for.
    pub fn describe(&self, receiver: Ipv4Addr) -> String {
        let words = self.state.describe(receiver);
        if !self.state.is_stopped() {
            return words;
        }
        let left = self.next_look_ns.map(|at| at - local_now_ns());
        match left.filter(|left| *left > 0) {
            Some(left) => {
                let seconds = (left + 999_999_999) / 1_000_000_000;
                format!("{words}. Looks again in {seconds} s")
            }
            None => format!("{words}. Asking for it every 2 s; goes on when it is heard"),
        }
    }
}

const STATUS_WORDS: usize = 4;
const CANNOT_PING: u64 = 1 << 8;

/// Reads one leg's [`KeepAliveStatus`] from any thread, without a lock.
#[derive(Clone)]
pub struct KeepAliveReader {
    shared: Arc<Shared>,
}

impl KeepAliveReader {
    /// The receiver's address.
    pub fn receiver(&self) -> Ipv4Addr {
        *self.shared.to.ip()
    }

    /// The status as last judged: five times a second.
    pub fn status(&self) -> KeepAliveStatus {
        let [state, sign, stops, look] = self.shared.status.read();
        let time = |word: u64| Some(word as i64).filter(|ns| *ns != i64::MIN);
        KeepAliveStatus {
            state: KeepAliveState::from_word(state & 0xff),
            last_sign_ns: time(sign),
            stops,
            can_ping: state & CANNOT_PING == 0,
            next_look_ns: time(look),
        }
    }
}

impl std::fmt::Debug for KeepAliveReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("KeepAliveReader")
            .field(&self.status())
            .finish()
    }
}

/// What the sending thread says of the newest packet: SSRC and timestamp,
/// when it left, packets and bytes sent.
const MEDIA_WORDS: usize = 4;

struct Shared {
    to: SocketAddrV4,
    interface: Ipv4Addr,
    /// What is done with the packets now, a [`Sending`]: read for each.
    sending: AtomicU8,
    /// The port the stream is sent from, 0 until known.
    #[cfg(not(windows))]
    from_port: AtomicU16,
    /// A new handle on the socket it is sent from, for [`Refusals`].
    #[cfg(windows)]
    from: Mutex<Option<UdpSocket>>,
    media: Snapshot<MEDIA_WORDS>,
    status: Snapshot<STATUS_WORDS>,
}

impl Shared {
    fn sending(&self) -> Sending {
        match self.sending.load(Ordering::Relaxed) {
            0 => Sending::All,
            1 => Sending::Look,
            _ => Sending::None,
        }
    }
}

/// The machines this process sends unicast streams to, each with the
/// interface: what one stream learns of a machine counts for all. An entry
/// goes with its last stream.
static MACHINES: Mutex<Vec<Known>> = Mutex::new(Vec::new());
/// The interface, the machine's address, and what is known of it.
type Known = (Ipv4Addr, Ipv4Addr, Weak<Mutex<Machine>>);

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn machine_at(interface: Ipv4Addr, address: Ipv4Addr) -> Arc<Mutex<Machine>> {
    let mut all = locked(&MACHINES);
    all.retain(|(_, _, machine)| machine.strong_count() > 0);
    let known = all
        .iter()
        .find(|(from, to, _)| (*from, *to) == (interface, address))
        .and_then(|(_, _, machine)| machine.upgrade());
    known.unwrap_or_else(|| {
        let new = Arc::new(Mutex::new(Machine::default()));
        all.push((interface, address, Arc::downgrade(&new)));
        new
    })
}

/// How a thread is told to end while it waits.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    changed: Condvar,
}

impl Bell {
    fn ring(&self) {
        *locked(&self.rung) = true;
        self.changed.notify_all();
    }

    /// Waits for `time`, or until rung: whether it was.
    fn wait(&self, time: Duration) -> bool {
        let rung = locked(&self.rung);
        let (rung, _) = self
            .changed
            .wait_timeout_while(rung, time, |rung| !*rung)
            .unwrap_or_else(|e| e.into_inner());
        *rung
    }
}

/// How often the signs are read: also the bound on how often anything that
/// comes in is looked at.
const TICK: Duration = Duration::from_millis(200);
/// The most datagrams read from one socket in a tick: more than the
/// system keeps for it ([`QUEUE_BYTES`]), so that a flood of forged ones
/// does not hold back a real one behind them.
const MOST_READ: usize = 4096;
/// The buffer asked for a socket that reports come in on.
const QUEUE_BYTES: usize = 1 << 20;
/// The own interface is looked at, and the ARP table read, this often.
const SLOW_NS: i64 = 1_000_000_000;
/// Between two pings while the stream is sent.
const PING_NS: i64 = 5_000_000_000;
/// Between two packets that look whether the port is open.
const LOOK_PACKET_NS: i64 = 50_000_000;
/// A tick later than this found this machine asleep, or the program
/// stopped: what it did not hear meanwhile says nothing.
const STOOD_STILL_NS: i64 = 3_000_000_000;
/// The ports that a receiver's reports come from, and may be answered on
/// besides the one after the stream's; and for how long after the last.
const MOST_PORTS: usize = 3;
const PORT_KEPT_NS: i64 = 45_000_000_000;

/// The time to the next report: 5 s, by chance from half to one and a half
/// times that and made up for as RFC 3550 6.3.1 has it (2.05 to 6.16 s).
/// 5 % of the bandwidth would allow more in every format this crate sends
/// (RFC 3551 section 2); the least interval rules.
fn report_interval_ns() -> i64 {
    let mut random = [0u8; 4];
    let _ = getrandom::fill(&mut random);
    let part = f64::from(u32::from_ne_bytes(random)) / f64::from(u32::MAX);
    (5e9 * (0.5 + part) / 1.218_28) as i64
}

/// A name for RTCP that says nothing of the machine: `N` random hex digits
/// (RFC 7022 asks for 96 bits or more).
fn random_cname<const N: usize>() -> [u8; N] {
    let mut name = [0u8; N];
    let _ = getrandom::fill(&mut name);
    name.map(|byte| b"0123456789abcdef"[(byte & 15) as usize])
}

/// The wall clock as NTP has it.
fn ntp_now() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // Seconds from 1900 to 1970; the upper half wraps in 2036, as NTP's.
    let seconds = since.as_secs().wrapping_add(2_208_988_800) << 32;
    seconds | ((u64::from(since.subsec_nanos()) << 32) / 1_000_000_000)
}

/// The keep-alive of one leg of a unicast stream: a thread of its own,
/// which ends (with a goodbye to the receiver) when this is dropped. The
/// sending thread only reads and writes a few atomics.
pub(crate) struct Watcher {
    shared: Arc<Shared>,
    bell: Arc<Bell>,
    thread: Option<JoinHandle<()>>,
    /// Packets to go until the next one that is sent though stopped.
    until_look: i64,
    look_every: i64,
    sent: (u32, u32),
}

impl Watcher {
    /// Watches the receiver at `to` of a stream of `rate` frames a second,
    /// `packet_ns` long each packet, sent from `interface`. With
    /// `reports` off no RTCP is sent, and pings and refusals are all there is.
    pub(crate) fn start(
        interface: Ipv4Addr,
        to: SocketAddrV4,
        policy: KeepAlive,
        reports: bool,
        rate: u32,
        packet_ns: i64,
    ) -> io::Result<Watcher> {
        let shared = Arc::new(Shared {
            to,
            interface,
            sending: AtomicU8::new(0),
            #[cfg(not(windows))]
            from_port: AtomicU16::new(0),
            #[cfg(windows)]
            from: Mutex::new(None),
            media: Snapshot::new([0; MEDIA_WORDS]),
            status: Snapshot::new([0, i64::MIN as u64, 0, i64::MIN as u64]),
        });
        let bell = Arc::new(Bell::default());
        let mut watch = Watch::new(shared.clone(), policy, reports, rate);
        let rung = bell.clone();
        let thread = std::thread::Builder::new()
            .name("keep-alive".into())
            .spawn(move || {
                while !rung.wait(TICK) {
                    watch.tick(local_now_ns());
                }
                watch.goodbye();
            })?;
        Ok(Watcher {
            shared,
            bell,
            thread: Some(thread),
            until_look: 0,
            look_every: (LOOK_PACKET_NS / packet_ns.max(1)).max(1),
            sent: (0, 0),
        })
    }

    pub(crate) fn reader(&self) -> KeepAliveReader {
        KeepAliveReader {
            shared: self.shared.clone(),
        }
    }

    /// The media socket: the refusals of what it sends are heard on a
    /// socket beside it, on the same port (see [`Refusals`]). It is never
    /// connected itself, and its own errors never touched: a refusal
    /// reported there would take the place of a packet. On Windows it was
    /// not when tried, and they are heard on a second handle of the socket
    /// itself; should a send be given one, it is made again.
    pub(crate) fn sends_from(&self, socket: &UdpSocket) {
        #[cfg(not(windows))]
        {
            signs::share_port(socket);
            let port = socket.local_addr().map_or(0, |a| a.port());
            self.shared.from_port.store(port, Ordering::Relaxed);
        }
        #[cfg(windows)]
        {
            *locked(&self.shared.from) = crate::windows::socket::hear_refusals(socket).ok();
        }
    }

    /// Whether the stream is stopped. One atomic load.
    pub(crate) fn stopped(&self) -> bool {
        self.shared.sending() != Sending::All
    }

    /// Whether the packet due now is sent: every one while the stream is
    /// sent; while it is stopped, one every 50 ms in a look, else none.
    /// Called once for each.
    pub(crate) fn admits(&mut self) -> bool {
        match self.shared.sending() {
            Sending::All => return true,
            Sending::None => return false,
            Sending::Look => {}
        }
        self.until_look -= 1;
        let look = self.until_look <= 0;
        if look {
            self.until_look = self.look_every;
        }
        look
    }

    /// `packet` left at local time `now`.
    pub(crate) fn sent(&mut self, packet: &[u8], now: i64) {
        let Some(head) = packet.first_chunk::<12>() else {
            return;
        };
        let word =
            |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        self.sent.0 = self.sent.0.wrapping_add(1);
        self.sent.1 = self.sent.1.wrapping_add((packet.len() - 12) as u32);
        self.shared.media.write([
            u64::from(word(8)) << 32 | u64::from(word(4)),
            now as u64,
            u64::from(self.sent.0),
            u64::from(self.sent.1),
        ]);
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.bell.ring();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The watching thread's own state.
struct Watch {
    shared: Arc<Shared>,
    judge: Judge,
    id: u64,
    machine: Arc<Mutex<Machine>>,
    rate: u32,
    /// The RTCP socket, on a port of its own; `None` when reports are off
    /// or it could not be opened (tried again).
    rtcp: Option<UdpSocket>,
    reports: bool,
    cname: [u8; 28],
    next_report: i64,
    last_report: i64,
    /// Where reports came from last, and when.
    ports: Vec<(u16, i64)>,
    ping: Ping,
    next_ping: i64,
    last_ping: i64,
    refusals: Refusals,
    neighbours: Neighbours,
    next_slow: i64,
    /// Time with no working interface of our own is not the receiver's
    /// silence.
    link_down: bool,
    last_tick: Option<i64>,
}

impl Watch {
    fn new(shared: Arc<Shared>, policy: KeepAlive, reports: bool, rate: u32) -> Watch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (now, id) = (local_now_ns(), NEXT.fetch_add(1, Ordering::Relaxed));
        let machine = machine_at(shared.interface, *shared.to.ip());
        locked(&machine).joined();
        Watch {
            judge: Judge::new(id, policy, now),
            id,
            machine,
            rate,
            rtcp: None,
            reports,
            cname: random_cname(),
            next_report: now,
            last_report: i64::MIN,
            ports: Vec::with_capacity(MOST_PORTS),
            ping: Ping::new(shared.interface, *shared.to.ip()),
            next_ping: now,
            last_ping: now,
            #[cfg(not(windows))]
            refusals: Refusals::new(shared.interface, shared.to),
            #[cfg(windows)]
            refusals: Refusals(None),
            neighbours: Neighbours::new(shared.interface, *shared.to.ip()),
            next_slow: now,
            link_down: false,
            last_tick: None,
            shared,
        }
    }

    fn tick(&mut self, now: i64) {
        let slow = now >= self.next_slow;
        if slow {
            self.next_slow = now + SLOW_NS;
            self.link_down = crate::link::link_up(self.shared.interface) == Some(false);
        }
        let last = self.last_tick.replace(now);
        if self.link_down || last.is_some_and(|last| now - last > STOOD_STILL_NS) {
            self.judge.stood_still(now);
        }
        if !self.link_down {
            self.look(now, slow);
        }
        let packets = self.shared.media.read()[2] as u32;
        let was = self.judge.stopped();
        let (state, sending, sign) = {
            let mut machine = locked(&self.machine);
            let (state, sending) = self.judge.judge(&mut machine, packets, now);
            (state, sending, self.judge.last_sign(&machine))
        };
        let mode = match sending {
            Sending::All => 0,
            Sending::Look => 1,
            Sending::None => 2,
        };
        self.shared.sending.store(mode, Ordering::Relaxed);
        if was != self.judge.stopped() {
            // The schedule of the new state, at once.
            (self.next_report, self.next_ping) = (now, now);
        } else if sending == Sending::Look {
            // A look ends well only with a ping asked for at its end.
            self.next_ping = self.next_ping.min(self.last_ping + SLOW_NS);
        }
        let cannot = if self.ping.allowed() { 0 } else { CANNOT_PING };
        self.shared.status.write([
            state.word() | cannot,
            sign.unwrap_or(i64::MIN) as u64,
            self.judge.stops(),
            self.judge.waits_until(now).unwrap_or(i64::MIN) as u64,
        ]);
    }

    /// Asks what is due, and reads what came.
    fn look(&mut self, now: i64, slow: bool) {
        // Read first: an answer is judged by what was asked before it.
        self.read_reports(now);
        #[cfg(not(windows))]
        let refused = {
            let port = self.shared.from_port.load(Ordering::Relaxed);
            let ssrc = (self.shared.media.read()[0] >> 32) as u32;
            self.refusals.read(port, ssrc)
        };
        #[cfg(windows)]
        let refused = {
            if let Some(socket) = locked(&self.shared.from).take() {
                self.refusals.0 = Some(socket);
            }
            self.refusals.read()
        };
        let hush = {
            let mut machine = locked(&self.machine);
            self.ping.read(|asked| machine.answered(asked));
            if refused {
                self.judge.refused(&mut machine, now);
            }
            machine.looked_at(now)
        };
        if slow {
            let there = self.neighbours.read(self.ping.address());
            self.judge.neighbour(there, now);
        }
        // After a goodbye, one a second: a receiver that is only started
        // again answers the first it hears.
        if self.judge.doubtful() {
            let soon = self.last_report.saturating_add(SLOW_NS);
            self.next_report = self.next_report.min(soon);
        }
        // The first one as soon as the first packet has left; none while a
        // stream looks at a port of that machine: a report to a closed port
        // would use up the refusal it waits for.
        if now >= self.next_report && !hush && self.info(now).is_some() {
            self.report(now);
            self.next_report = now
                + if self.judge.stopped() {
                    ASK_NS
                } else {
                    report_interval_ns()
                };
        }
        if now >= self.next_ping {
            self.ping.send(now);
            self.last_ping = now;
            self.next_ping = now
                + if self.judge.stopped() {
                    ASK_NS
                } else {
                    PING_NS
                };
        }
    }

    fn open(&mut self) -> Option<&UdpSocket> {
        if !self.reports {
            return None;
        }
        if self.rtcp.is_none() {
            let interface = self.shared.interface;
            // Marked as the stream is (AES67-2023 6.2).
            let socket = net::open_sender(interface, 1, net::DSCP_MEDIA).ok()?;
            socket.set_nonblocking(true).ok()?;
            let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(QUEUE_BYTES);
            let from = [IpAddr::V4(*self.shared.to.ip())];
            net::drop_other_sources(&socket, &from);
            if let Some(index) = net::interface_index(interface) {
                let _ = net::hold_unicast_to_interface(&socket, index);
            }
            self.rtcp = Some(socket);
        }
        self.rtcp.as_ref()
    }

    /// Our report on the stream now, if anything of it was sent yet.
    fn info(&self, now: i64) -> Option<(u32, SenderInfo)> {
        let [ids, at, packets, octets] = self.shared.media.read();
        if packets == 0 {
            return None;
        }
        let (ssrc, timestamp) = ((ids >> 32) as u32, ids as u32);
        let since = i128::from(now - at as i64) * i128::from(self.rate) / 1_000_000_000;
        let info = SenderInfo::new(
            ntp_now(),
            timestamp.wrapping_add(since as u32),
            packets as u32,
            octets as u32,
        );
        Some((ssrc, info))
    }

    /// Sends a sender report to the port after the stream's, and to those
    /// of the receiver's machine that reports came from lately: a receiver
    /// that finds the first taken has only one of its own.
    fn report(&mut self, now: i64) {
        let Some((ssrc, info)) = self.info(now) else {
            return;
        };
        // With reports off, too: the judge gives a receiver that reports
        // its time before it looks for another.
        self.last_report = now;
        self.judge.report_sent(info.middle(), now);
        let (to, port) = (*self.shared.to.ip(), self.shared.to.port());
        let mut out = [0u8; MAX_BYTES];
        let length = Outgoing::new(ssrc, &self.cname)
            .sender(&info)
            .write(&mut out);
        self.ports.retain(|(_, at)| now - at < PORT_KEPT_NS);
        let ports = self.ports.clone();
        let Some(socket) = self.open() else {
            return;
        };
        let mut gone = false;
        let next = port.checked_add(1);
        let asked = ports.iter().map(|(port, _)| *port);
        for port in next.into_iter().chain(asked.filter(|p| Some(*p) != next)) {
            if let Err(error) = socket.send_to(&out[..length], (to, port)) {
                gone |= crate::link::is_gone(&error);
            }
        }
        if gone {
            // Opened again for the next one: the address may be new.
            self.rtcp = None;
        }
    }

    fn read_reports(&mut self, now: i64) {
        let Some(socket) = &self.rtcp else {
            return;
        };
        let ssrc = (self.shared.media.read()[0] >> 32) as u32;
        let mut buffer = [0u8; 1500];
        let mut asked = false;
        for _ in 0..MOST_READ {
            let (length, from) = match socket.recv_from(&mut buffer) {
                Ok(read) => read,
                Err(error) if net::is_datagram_error(&error) => continue,
                Err(_) => break,
            };
            let SocketAddr::V4(from) = from else {
                continue;
            };
            if from.ip() != self.shared.to.ip() {
                continue;
            }
            let Ok(report) = Compound::read(&buffer[..length]) else {
                continue;
            };
            let Some(about) = report.about(ssrc) else {
                continue;
            };
            let goodbye = report.says_goodbye();
            let proven = self.judge.report(about.last_sr, goodbye, now);
            asked |= !proven || goodbye;
            self.ports.retain(|(port, _)| *port != from.port());
            if !goodbye {
                if self.ports.len() == MOST_PORTS {
                    self.ports.remove(0);
                }
                self.ports.push((from.port(), now));
            }
        }
        // It has none of our reports yet, or says goodbye and may be
        // started again: one goes out now, not more than one a second.
        if asked && now - self.last_report >= SLOW_NS {
            self.next_report = now;
        }
    }

    /// The stream ends: said to the receiver.
    fn goodbye(&mut self) {
        locked(&self.machine).leave(self.id, local_now_ns());
        let Some((ssrc, info)) = self.info(local_now_ns()) else {
            return;
        };
        let (Some(socket), Some(port)) = (&self.rtcp, self.shared.to.port().checked_add(1)) else {
            return;
        };
        let mut out = [0u8; MAX_BYTES];
        let length = Outgoing::new(ssrc, &self.cname)
            .sender(&info)
            .goodbye()
            .write(&mut out);
        let _ = socket.send_to(&out[..length], (*self.shared.to.ip(), port));
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        locked(&self.machine).left(self.id);
    }
}

#[cfg(test)]
pub(crate) mod tests;
