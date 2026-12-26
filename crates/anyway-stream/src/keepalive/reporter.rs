// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The receiver's end: reports on a unicast stream to whoever sends it
//! (RTCP, RFC 3550 section 6; AES67-2023 clause 6.3), so that a sender
//! knows that its receiver is there.
//!
//! One report goes out every 5 s or so, whatever comes in, to one address:
//! the stream's source. One more, at most once a second, answers the first
//! report of a sender that is new or was silent, and is never longer than
//! what it answers. A sender that is known only by its report (no packet of
//! the stream came, and its description names no source) is answered, a
//! datagram for a datagram, and is sent nothing by itself: so a forged
//! address gets no more from here than the forger spent.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::thread::JoinHandle;

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use super::{random_cname, report_interval_ns, Bell, MOST_READ, QUEUE_BYTES, TICK};
use crate::net::{self, local_now_ns};
use crate::proto::rtcp::{Compound, Outgoing, ReportBlock, MAX_BYTES};
use crate::ring::Snapshot;

const S: i64 = 1_000_000_000;
/// A sender is held to its RTCP address and port while its reports come
/// at least this often: another port of the same address (a NAT that moved
/// it) is taken after that, and a forger does not push the real one aside.
const HELD_NS: i64 = 15 * S;
/// A sender that was silent for this long is answered at once.
const NEW_AGAIN_NS: i64 = 10 * S;
/// Reports end this long after the last packet and the last report.
const OVER_NS: i64 = 60 * S;
/// Packets are "coming" for this long after the last.
const COMING_NS: i64 = 5 * S;

const WORDS: usize = 5;

/// What the receiving thread notes of each packet of one leg: the figures
/// of RFC 3550 A.1, A.3 and A.8. No allocation, no lock, no system call.
pub(crate) struct Tally {
    shared: Arc<Snapshot<WORDS>>,
    rate: i64,
    ssrc: u32,
    source: u32,
    /// The highest sequence number, extended, and the first; none before
    /// the first packet.
    highest: u32,
    first: Option<u32>,
    received: u32,
    /// Sixteen times the jitter, and the last packet's transit.
    jitter16: u32,
    transit: u32,
}

impl Tally {
    /// A packet of the stream came from `source` at local time `arrival`.
    pub(crate) fn packet(&mut self, packet: &[u8], source: Ipv4Addr, arrival: i64) {
        let Some(head) = packet.first_chunk::<12>() else {
            return;
        };
        let word =
            |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        let sequence = u16::from_be_bytes([head[2], head[3]]);
        let (timestamp, ssrc, source) = (word(4), word(8), u32::from(source));
        let units = (i128::from(arrival) * i128::from(self.rate) / i128::from(S)) as u32;
        let transit = units.wrapping_sub(timestamp);
        // Ahead by less than half the numbers is later, else earlier.
        let ahead = i32::from(sequence.wrapping_sub(self.highest as u16) as i16);
        // Another stream, or one that jumped: counted anew.
        let anew = self.first.is_none()
            || (ssrc, source) != (self.ssrc, self.source)
            || !(-1000..=3000).contains(&ahead);
        if anew {
            // From 65,536, so that a packet before the first is no wrap.
            let first = 0x1_0000 | u32::from(sequence);
            (self.ssrc, self.source) = (ssrc, source);
            (self.highest, self.first, self.received) = (first, Some(first), 0);
            self.jitter16 = 0;
        } else {
            if ahead > 0 {
                self.highest = self.highest.wrapping_add(ahead as u32);
            }
            let moved = (transit.wrapping_sub(self.transit) as i32).unsigned_abs();
            // A step of the sender's clock is no jitter.
            if i64::from(moved) < self.rate {
                self.jitter16 = self.jitter16 + moved - ((self.jitter16 + 8) >> 4);
            }
        }
        self.transit = transit;
        self.received = self.received.wrapping_add(1);
        let expected = self
            .highest
            .wrapping_sub(self.first.unwrap_or(self.highest))
            .wrapping_add(1);
        self.shared.write([
            u64::from(self.ssrc) << 32 | u64::from(self.source),
            u64::from(expected) << 32 | u64::from(self.received),
            u64::from(self.highest) << 32 | u64::from(self.jitter16 >> 4),
            arrival as u64,
            1,
        ]);
    }
}

/// What [`Tally`] noted.
#[derive(Clone, Copy)]
struct Media {
    ssrc: u32,
    source: Ipv4Addr,
    expected: u32,
    received: u32,
    highest: u32,
    jitter: u32,
    at: i64,
}

fn read(shared: &Snapshot<WORDS>) -> Option<Media> {
    let [ids, counts, more, at, any] = shared.read();
    (any != 0).then_some(Media {
        ssrc: (ids >> 32) as u32,
        source: Ipv4Addr::from(ids as u32),
        expected: (counts >> 32) as u32,
        received: counts as u32,
        highest: (more >> 32) as u32,
        jitter: more as u32,
        at: at as i64,
    })
}

/// A sender whose reports came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Peer {
    from: SocketAddrV4,
    ssrc: u32,
    /// Its last report: the middle of its NTP time, and when it came.
    last_sr: u32,
    at: i64,
    /// Whether the stream comes from its address, or is described to.
    known: bool,
    /// When a report of it last came to the port after the stream's.
    on_next: Option<i64>,
}

/// Whom to report to, and when, with no I/O.
struct Reporting {
    /// The sources the stream is taken from (none: any).
    allowed: Vec<Ipv4Addr>,
    /// The port the stream is sent to.
    port: u16,
    ssrc: u32,
    cname: [u8; 24],
    peer: Option<Peer>,
    next: i64,
    last: i64,
    /// Expected and received at the last report.
    before: (u32, u32),
}

impl Reporting {
    fn new(allowed: Vec<Ipv4Addr>, port: u16, now: i64) -> Reporting {
        let mut ssrc = [0u8; 4];
        let _ = getrandom::fill(&mut ssrc);
        Reporting {
            allowed,
            port,
            ssrc: u32::from_ne_bytes(ssrc),
            cname: random_cname(),
            peer: None,
            next: now + report_interval_ns() / 2,
            last: i64::MIN,
            before: (0, 0),
        }
    }

    /// A datagram of `from` came, to the port after the stream's
    /// (`on_next`) or to our own: the answer to it, written into `out`, if
    /// it gets one at once.
    fn heard(
        &mut self,
        datagram: &[u8],
        from: SocketAddrV4,
        on_next: bool,
        media: Option<Media>,
        now: i64,
        out: &mut [u8],
    ) -> Option<usize> {
        let report = Compound::read(datagram).ok()?;
        let info = report.sender_info()?;
        let coming = media.filter(|m| now - m.at < COMING_NS);
        let fits = match coming {
            // The stream's own sender only.
            Some(media) => *from.ip() == media.source && report.from() == media.ssrc,
            None => self.allowed.is_empty() || self.allowed.contains(from.ip()),
        };
        if !fits {
            return None;
        }
        let held = self.peer.filter(|peer| {
            now - peer.at < HELD_NS && coming.is_none_or(|media| media.ssrc == peer.ssrc)
        });
        if held.is_some_and(|peer| (peer.from, peer.ssrc) != (from, report.from())) {
            return None;
        }
        if report.says_goodbye() {
            self.peer = None;
            return None;
        }
        let new = self
            .peer
            .is_none_or(|peer| peer.ssrc != report.from() || now - peer.at >= NEW_AGAIN_NS);
        let known = self.allowed.contains(from.ip())
            || media.is_some_and(|media| media.source == *from.ip());
        self.peer = Some(Peer {
            from,
            ssrc: report.from(),
            last_sr: info.middle(),
            at: now,
            known,
            on_next: on_next
                .then_some(now)
                .or(held.and_then(|peer| peer.on_next)),
        });
        // One known by its report only has no schedule: each is answered.
        if !new && known {
            return None;
        }
        if self.last != i64::MIN && now - self.last < S {
            // One left just now, to where nobody may listen: soon again.
            self.next = self.next.min(self.last + S);
            return None;
        }
        let length = self.write(media, now, false, out);
        if length > datagram.len() {
            // Not longer than what it answers: with the schedule, then.
            return None;
        }
        self.sent(media, now);
        Some(length)
    }

    /// Whether reports leave from the port after the stream's: where the
    /// sender's come in, so that a firewall at its end takes ours for the
    /// answers they are.
    fn answers_from_next(&self, now: i64) -> bool {
        self.peer
            .and_then(|peer| peer.on_next)
            .is_some_and(|at| now - at < HELD_NS)
    }

    fn sent(&mut self, media: Option<Media>, now: i64) {
        self.last = now;
        self.next = now + report_interval_ns();
        if let Some(media) = media {
            self.before = (media.expected, media.received);
        }
    }

    /// Where reports go: to the sender that reports; else to the stream's
    /// source, on the port after the stream's.
    fn to(&self, media: Option<Media>, now: i64) -> Option<SocketAddrV4> {
        let recent = |at: i64| now - at < OVER_NS;
        if let Some(peer) = self.peer.filter(|peer| peer.known && recent(peer.at)) {
            return Some(peer.from);
        }
        let media = media.filter(|media| recent(media.at))?;
        Some(SocketAddrV4::new(media.source, self.port.checked_add(1)?))
    }

    /// The report due at `now`, if one is.
    fn due(
        &mut self,
        media: Option<Media>,
        now: i64,
        out: &mut [u8],
    ) -> Option<(usize, SocketAddrV4)> {
        if now < self.next {
            return None;
        }
        let Some(to) = self.to(media, now) else {
            self.next = now + S;
            return None;
        };
        let length = self.write(media, now, false, out);
        self.sent(media, now);
        Some((length, to))
    }

    /// The goodbye, if anybody was reported to.
    fn goodbye(
        &self,
        media: Option<Media>,
        now: i64,
        out: &mut [u8],
    ) -> Option<(usize, SocketAddrV4)> {
        let to = self.to(media, now).filter(|_| self.last != i64::MIN)?;
        Some((self.write(media, now, true, out), to))
    }

    fn write(&self, media: Option<Media>, now: i64, goodbye: bool, out: &mut [u8]) -> usize {
        let peer = self
            .peer
            .filter(|peer| media.is_none_or(|m| m.ssrc == peer.ssrc || now - m.at >= COMING_NS));
        let media = media.filter(|m| peer.is_none_or(|peer| peer.ssrc == m.ssrc));
        let source = peer.map(|p| p.ssrc).or(media.map(|m| m.ssrc));
        let block = source.map(|source| {
            let mut block = ReportBlock::new(source);
            if let Some(m) = media {
                let expected = m.expected.wrapping_sub(self.before.0);
                let received = m.received.wrapping_sub(self.before.1);
                let lost = expected.wrapping_sub(received) as i32;
                if lost > 0 && expected > 0 && expected <= m.expected {
                    block.fraction_lost =
                        (u64::from(lost as u32) * 256 / u64::from(expected)).min(255) as u8;
                }
                block.lost = m.expected.wrapping_sub(m.received) as i32;
                block.highest = m.highest;
                block.jitter = m.jitter;
            }
            if let Some(peer) = peer {
                block.last_sr = peer.last_sr;
                let since = i128::from(now - peer.at) * 65_536 / i128::from(S);
                block.delay_since_last_sr = since.clamp(0, i128::from(u32::MAX)) as u32;
            }
            block
        });
        let mut outgoing = Outgoing::new(self.ssrc, &self.cname);
        if let Some(block) = &block {
            outgoing = outgoing.about(block);
        }
        if goodbye {
            outgoing = outgoing.goodbye();
        }
        outgoing.write(out)
    }
}

/// Reports on one unicast leg of a stream until dropped, from a thread of
/// its own.
pub(crate) struct Reporter {
    bell: Arc<Bell>,
    thread: Option<JoinHandle<()>>,
}

impl Reporter {
    /// Starts reporting on the stream sent to `to`, received on
    /// `interface` from the sources `allowed` (none: any), at `rate`
    /// frames a second. The tally goes to the receiving thread.
    pub(crate) fn start(
        interface: Ipv4Addr,
        to: SocketAddrV4,
        allowed: Vec<Ipv4Addr>,
        rate: u32,
    ) -> std::io::Result<(Reporter, Tally)> {
        let shared = Arc::new(Snapshot::new([0; WORDS]));
        let tally = Tally {
            shared: shared.clone(),
            rate: i64::from(rate),
            ssrc: 0,
            source: 0,
            highest: 0,
            first: None,
            received: 0,
            jitter16: 0,
            transit: 0,
        };
        let bell = Arc::new(Bell::default());
        let rung = bell.clone();
        let mut line = Line::new(interface, to);
        let mut reporting = Reporting::new(allowed, to.port(), local_now_ns());
        // Here, so that a sender's first report finds it open.
        line.open(local_now_ns());
        let thread = std::thread::Builder::new()
            .name("stream-reports".into())
            .spawn(move || {
                while !rung.wait(TICK) {
                    line.tick(&mut reporting, read(&shared), local_now_ns());
                }
                let mut out = [0u8; MAX_BYTES];
                let goodbye = reporting.goodbye(read(&shared), local_now_ns(), &mut out);
                let socket = line.leaves_by(&reporting, local_now_ns());
                if let (Some((length, to)), Some(socket)) = (goodbye, socket) {
                    let _ = socket.send_to(&out[..length], to);
                }
            })?;
        let thread = Some(thread);
        Ok((Reporter { bell, thread }, tally))
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        self.bell.ring();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The reporter's two sockets.
struct Line {
    interface: Ipv4Addr,
    to: SocketAddrV4,
    /// On the port after the stream's, where a sender's first reports come
    /// in: had only while nobody else wants that port. Tried for again and
    /// again: another receiver of the stream may have it until it closes.
    next: Option<UdpSocket>,
    /// On a port of its own. A report from there tells the sender where
    /// else to send its own.
    own: Option<UdpSocket>,
    /// Bound to any address, as the stream's was not this machine's then:
    /// what goes out may come from another, which the sender does not take.
    wild: bool,
    next_try: i64,
}

impl Line {
    fn new(interface: Ipv4Addr, to: SocketAddrV4) -> Line {
        Line {
            interface,
            to,
            next: None,
            own: None,
            wild: false,
            next_try: i64::MIN,
        }
    }

    fn bind(&self, address: Ipv4Addr, port: u16) -> std::io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        net::ignore_port_unreachable(&socket);
        // Without sharing: refused while anybody has the port.
        socket.bind(&SockAddr::from(SocketAddrV4::new(address, port)))?;
        socket.set_nonblocking(true)?;
        let _ = socket.set_recv_buffer_size(QUEUE_BYTES);
        let _ = socket.set_tos_v4(u32::from(net::DSCP_MEDIA) << 2);
        let socket = UdpSocket::from(socket);
        // From now on a receiver of a stream sent to this port may have it
        // too; its packets then end this one (see `tick`).
        super::signs::share_port(&socket);
        if let Some(index) = net::interface_index(self.interface) {
            let _ = net::hold_unicast_to_interface(&socket, index);
        }
        Ok(socket)
    }

    /// Opens what is not open, once a second at most.
    fn open(&mut self, now: i64) {
        if now < self.next_try || self.next.is_some() && self.own.is_some() && !self.wild {
            return;
        }
        self.next_try = now + S;
        // The stream's own address, so that what goes out comes from where
        // the sender sends; any, while it is not this machine's.
        let own = *self.to.ip();
        let assigned = crate::link::address_assigned(own);
        if self.wild && assigned {
            (self.next, self.own) = (None, None);
        }
        self.wild = !assigned;
        let address = match assigned {
            true => own,
            false => Ipv4Addr::UNSPECIFIED,
        };
        if self.own.is_none() {
            self.own = self.bind(address, 0).ok();
        }
        if self.next.is_none() {
            self.next = self
                .to
                .port()
                .checked_add(1)
                .and_then(|port| self.bind(address, port).ok());
        }
    }

    fn leaves_by(&self, reporting: &Reporting, now: i64) -> Option<&UdpSocket> {
        let next = self
            .next
            .as_ref()
            .filter(|_| reporting.answers_from_next(now));
        next.or(self.own.as_ref())
    }

    fn tick(&mut self, reporting: &mut Reporting, media: Option<Media>, now: i64) {
        self.open(now);
        let mut buffer = [0u8; 1500];
        let mut out = [0u8; MAX_BYTES];
        let (mut gone, mut wanted) = (false, false);
        for (socket, on_next) in [(&self.next, true), (&self.own, false)] {
            let Some(socket) = socket else {
                continue;
            };
            for _ in 0..MOST_READ {
                let (length, from) = match socket.recv_from(&mut buffer) {
                    Ok(read) => read,
                    Err(error) if net::is_datagram_error(&error) => continue,
                    Err(_) => break,
                };
                let SocketAddr::V4(from) = from else {
                    continue;
                };
                let datagram = &buffer[..length];
                // RTP's payload types never read as RTCP's (RFC 5761 4).
                wanted |= on_next
                    && length >= 12
                    && datagram[0] >> 6 == 2
                    && !(64..96).contains(&(datagram[1] & 0x7f));
                let answer = reporting.heard(datagram, from, on_next, media, now, &mut out);
                if let Some(length) = answer {
                    if let Err(error) = socket.send_to(&out[..length], from) {
                        gone |= crate::link::is_gone(&error);
                    }
                }
            }
        }
        if let Some((length, to)) = reporting.due(media, now, &mut out) {
            if let Some(socket) = self.leaves_by(reporting, now) {
                if let Err(error) = socket.send_to(&out[..length], to) {
                    gone |= crate::link::is_gone(&error);
                }
            }
        }
        if wanted {
            // A stream is sent there: its receiver has the port, now. If
            // there is none, and somebody forged a packet, it is ours
            // again a second later; until then reports come and go by our
            // own.
            self.next = None;
            self.next_try = now + S;
        }
        if gone {
            (self.next, self.own) = (None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::rtcp::SenderInfo;

    const SENDER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
    const OTHER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 66);

    fn reporting() -> Reporting {
        Reporting::new(Vec::new(), 5004, 0)
    }

    fn media(ssrc: u32, at: i64) -> Option<Media> {
        Some(Media {
            ssrc,
            source: SENDER,
            expected: 100,
            received: 90,
            highest: 0x1_0063,
            jitter: 3,
            at,
        })
    }

    /// A sender report as this crate's sender writes one.
    fn sr(ssrc: u32, middle: u32) -> Vec<u8> {
        let mut out = [0; MAX_BYTES];
        let info = SenderInfo::new(u64::from(middle) << 16, 0, 1, 1);
        let length = Outgoing::new(ssrc, &[b'a'; 28])
            .sender(&info)
            .write(&mut out);
        out[..length].to_vec()
    }

    fn at(ip: Ipv4Addr, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(ip, port)
    }

    #[test]
    fn a_new_senders_report_is_answered_at_once_and_no_longer() {
        let (mut r, mut out) = (reporting(), [0; MAX_BYTES]);
        let from = at(SENDER, 40_000);
        let asked = sr(7, 9);
        let length = r
            .heard(&asked, from, true, None, S, &mut out)
            .expect("answered");
        assert!(length <= asked.len(), "{length} for {}", asked.len());
        let answer = Compound::read(&out[..length]).unwrap();
        assert_eq!(answer.about(7).unwrap().last_sr, 9);
        // The next one waits for the schedule, which follows it.
        assert_eq!(
            r.heard(&sr(7, 10), from, true, media(7, 2 * S), 2 * S, &mut out),
            None
        );
        let (length, to) = (3..12)
            .find_map(|s| r.due(media(7, s * S), s * S, &mut out))
            .expect("due");
        assert_eq!(to, from);
        let block = Compound::read(&out[..length]).unwrap().about(7).unwrap();
        assert_eq!(
            (block.last_sr, block.lost, block.fraction_lost),
            (10, 10, 25)
        );
        assert_eq!((block.highest, block.jitter), (0x1_0063, 3));
    }

    /// A report left for the port nobody listens on, just before the
    /// sender's first one came: that one is answered a second later, not
    /// with the next in the schedule.
    #[test]
    fn a_sender_heard_just_after_a_report_is_answered_within_a_second() {
        let (mut r, mut out) = (reporting(), [0; MAX_BYTES]);
        let now = (1..10)
            .find(|s| r.due(media(7, s * S), s * S, &mut out).is_some())
            .expect("due")
            * S;
        let from = at(SENDER, 40_000);
        let soon = now + S / 5;
        assert_eq!(
            r.heard(&sr(7, 9), from, true, media(7, now), soon, &mut out),
            None
        );
        let (_, to) = r
            .due(media(7, now), now + S, &mut out)
            .expect("a second later");
        assert_eq!(to, from);
    }

    /// However many come, from however many addresses: a report a second
    /// at most, and none longer than what it answers.
    #[test]
    fn a_flood_of_forged_reports_makes_almost_nothing_go_out() {
        let (mut r, mut out) = (reporting(), [0; MAX_BYTES]);
        let (mut asked, mut answered, mut count) = (0, 0, 0);
        for n in 0..100_000u32 {
            let now = i64::from(n) * S / 10_000;
            let from = at(Ipv4Addr::from(0x0a00_0000 | n), 1000 + (n % 60_000) as u16);
            let datagram = sr(n, n);
            asked += datagram.len();
            if let Some(length) = r.heard(&datagram, from, true, None, now, &mut out) {
                answered += length;
                count += 1;
            }
            if let Some((length, _)) = r.due(None, now, &mut out) {
                answered += length;
                count += 1;
            }
        }
        // Ten seconds.
        assert!(count <= 10, "{count}");
        assert!(answered * 1000 < asked);
    }

    #[test]
    fn only_the_streams_own_sender_is_reported_to() {
        let (mut r, mut out) = (reporting(), [0; MAX_BYTES]);
        for (ssrc, from) in [(8, SENDER), (7, OTHER)] {
            let answer = r.heard(&sr(ssrc, 1), at(from, 9), true, media(7, S), S, &mut out);
            assert_eq!((answer, r.peer), (None, None));
        }
        // A forged one from its address but another port does not push it
        // aside, and does not change what it reads in the reports.
        let real = at(SENDER, 40_000);
        assert!(r
            .heard(&sr(7, 1), real, true, media(7, S), S, &mut out)
            .is_some());
        for s in 2..60 {
            if s % 5 == 0 {
                r.heard(
                    &sr(7, s as u32),
                    real,
                    true,
                    media(7, s * S),
                    s * S,
                    &mut out,
                );
            }
            r.heard(
                &sr(7, 0xbad),
                at(SENDER, 666),
                true,
                media(7, s * S),
                s * S,
                &mut out,
            );
            assert_eq!(r.peer.unwrap().from, real);
            assert_ne!(r.peer.unwrap().last_sr, 0xbad);
        }
        // Its port moves (NAT): followed once the old one is silent.
        let moved = at(SENDER, 50_000);
        let found = (60..90).find(|s| {
            r.heard(&sr(7, 5), moved, true, media(7, s * S), s * S, &mut out);
            r.peer.unwrap().from == moved
        });
        assert_eq!(found, Some(70));
        // A sender started again, with another SSRC: followed at once.
        let again = at(SENDER, 51_000);
        assert!(r
            .heard(&sr(9, 5), again, true, media(9, 95 * S), 95 * S, &mut out)
            .is_some());
    }

    #[test]
    fn with_a_source_filter_nobody_else_is_answered() {
        let mut r = Reporting::new(vec![SENDER], 5004, 0);
        let mut out = [0; MAX_BYTES];
        assert_eq!(
            r.heard(&sr(7, 1), at(OTHER, 9), true, None, S, &mut out),
            None
        );
        assert!(r
            .heard(&sr(7, 1), at(SENDER, 9), true, None, S, &mut out)
            .is_some());
    }

    #[test]
    fn a_sender_without_reports_is_told_on_the_next_port_until_it_is_gone() {
        let (mut r, mut out) = (reporting(), [0; MAX_BYTES]);
        assert_eq!(r.goodbye(media(7, S), S, &mut out), None, "never reported");
        let mut sent = 0;
        for s in 1..200 {
            // Its packets end after 20 s.
            if let Some((length, to)) = r.due(media(7, s.min(20) * S), s * S, &mut out) {
                assert_eq!(to, at(SENDER, 5005));
                let block = Compound::read(&out[..length]).unwrap().about(7).unwrap();
                assert_eq!((block.last_sr, block.delay_since_last_sr), (0, 0));
                assert!(s < 80, "{s}");
                sent += 1;
            }
        }
        assert!((10..=40).contains(&sent), "{sent}");
        let (length, _) = r.goodbye(media(7, 200 * S), 200 * S, &mut out).unwrap();
        assert!(Compound::read(&out[..length]).unwrap().says_goodbye());
    }

    fn tally() -> (Tally, Arc<Snapshot<WORDS>>) {
        let shared = Arc::new(Snapshot::new([0; WORDS]));
        let tally = Tally {
            shared: shared.clone(),
            rate: 48_000,
            ssrc: 0,
            source: 0,
            highest: 0,
            first: None,
            received: 0,
            jitter16: 0,
            transit: 0,
        };
        (tally, shared)
    }

    fn rtp(sequence: u16, timestamp: u32, ssrc: u32) -> [u8; 12] {
        let mut packet = [0x80; 12];
        packet[2..4].copy_from_slice(&sequence.to_be_bytes());
        packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
        packet[8..12].copy_from_slice(&ssrc.to_be_bytes());
        packet
    }

    #[test]
    fn the_figures_are_rfc_3550s_across_the_wrap() {
        let (mut tally, shared) = tally();
        assert!(read(&shared).is_none());
        for n in 0..200u32 {
            if n % 10 == 3 {
                continue; // lost
            }
            let sequence = 65_500u16.wrapping_add(n as u16);
            tally.packet(&rtp(sequence, n * 48, 7), SENDER, i64::from(n) * 1_000_000);
        }
        let m = read(&shared).unwrap();
        assert_eq!((m.expected, m.received), (200, 180));
        assert_eq!(m.highest, 0x1_0000 + 65_500 + 199);
        assert_eq!((m.ssrc, m.source, m.jitter), (7, SENDER, 0));
        // Swapped and late by a millisecond each: jitter, nothing lost.
        for n in (200..2000u32).step_by(2) {
            for (n, late) in [(n + 1, 0), (n, 2_000_000)] {
                let sequence = 65_500u16.wrapping_add(n as u16);
                tally.packet(
                    &rtp(sequence, n * 48, 7),
                    SENDER,
                    i64::from(n) * 1_000_000 + late,
                );
            }
        }
        let m = read(&shared).unwrap();
        assert_eq!((m.expected, m.received), (2000, 1980));
        assert!((60..=100).contains(&m.jitter), "{}", m.jitter);
        // Another SSRC is another stream.
        tally.packet(&rtp(5, 5, 8), SENDER, 0);
        let m = read(&shared).unwrap();
        assert_eq!((m.ssrc, m.expected, m.received), (8, 1, 1));
    }

    /// A sender known by its report only, as before the first packet of a
    /// stream described without its source: a datagram for a datagram.
    #[test]
    fn a_sender_known_only_by_a_report_gets_one_answer_and_no_more() {
        let (mut r, mut out) = (reporting(), [0; MAX_BYTES]);
        let (from, asked) = (at(OTHER, 9), sr(7, 1));
        assert!(r.heard(&asked, from, true, None, S, &mut out).is_some());
        for s in 2..200 {
            assert_eq!(r.due(None, s * S, &mut out), None);
        }
        assert_eq!(r.goodbye(None, 200 * S, &mut out), None);
        // The real one repeats its question, and an answer may be lost.
        assert!(r
            .heard(&asked, from, true, None, 201 * S, &mut out)
            .is_some());
        assert!(r
            .heard(&asked, from, true, None, 203 * S, &mut out)
            .is_some());
    }

    fn port_of(socket: &Option<UdpSocket>) -> Option<u16> {
        Some(socket.as_ref()?.local_addr().unwrap().port())
    }

    /// Two ports in a row, free.
    fn two_ports() -> SocketAddrV4 {
        let here = Ipv4Addr::LOCALHOST;
        (0..50)
            .find_map(|_| {
                let probe = UdpSocket::bind((here, 0)).ok()?;
                let port = probe.local_addr().ok()?.port();
                UdpSocket::bind((here, port.checked_add(1)?)).ok()?;
                Some(SocketAddrV4::new(here, port))
            })
            .expect("two free ports")
    }

    /// The port after the stream's belongs to a stream that is sent there,
    /// and is ours again when that ends, or never was.
    #[test]
    fn a_stream_sent_to_the_next_port_gets_it() {
        let (here, to) = (Ipv4Addr::LOCALHOST, two_ports());
        let next = SocketAddrV4::new(here, to.port() + 1);
        let mut line = Line::new(here, to);
        line.open(0);
        assert_eq!(port_of(&line.next), Some(next.port()));
        // Another program's receiver may still open it.
        let theirs = net::open_receiver(here, next.port(), here, true).expect("opened beside");
        let sender = UdpSocket::bind((here, 0)).unwrap();
        sender.send_to(&rtp(1, 0, 1), next).unwrap();
        // On some systems theirs gets it at once.
        let mut buffer = [0; 100];
        let at_once = theirs.recv(&mut buffer).is_ok();
        let (mut r, own) = (reporting(), port_of(&line.own));
        line.tick(&mut r, None, S);
        if !at_once {
            assert!(line.next.is_none(), "let go");
            sender.send_to(&rtp(9, 0, 1), next).unwrap();
            assert!(theirs.recv(&mut buffer).is_ok(), "now it is theirs");
            line.tick(&mut r, None, 3 * S);
            assert!(line.next.is_none(), "theirs as long as they want it");
        }
        drop(theirs);
        line.tick(&mut r, None, 5 * S);
        assert_eq!(port_of(&line.next), Some(next.port()));
        assert_eq!(port_of(&line.own), own);
    }

    /// Two receivers of one stream: the second has the port when the first
    /// closes.
    #[test]
    fn the_second_of_two_receivers_gets_the_port_after_the_first() {
        let (here, to) = (Ipv4Addr::LOCALHOST, two_ports());
        let (mut one, mut two) = (Line::new(here, to), Line::new(here, to));
        one.open(0);
        two.open(0);
        assert!(two.next.is_none() && two.own.is_some());
        drop(one);
        two.open(S);
        assert_eq!(port_of(&two.next), Some(to.port() + 1));
    }
}
