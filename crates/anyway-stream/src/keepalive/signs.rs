// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The signs of life other than reports, as each system gives them without
//! a privilege: answered pings, a refused port, and the ARP table.
//!
//! | | Linux | macOS | Windows |
//! |---|---|---|---|
//! | Ping | ICMP datagram socket, where `net.ipv4.ping_group_range` allows it | ICMP datagram socket | `IcmpSendEcho2Ex` |
//! | Refused port | the error queue of a socket beside the stream's | an error on such a socket | an error on a read of the stream's own |
//! | Address resolved | `/proc/net/arp` | a refused ping send says no | a ping's status says no |
//!
//! Tried on Linux, and on one real Windows 11 machine on loopback (pings
//! and refused ports). macOS is written from its documentation.

#[cfg(not(windows))]
use std::io;
#[cfg(not(windows))]
use std::net::SocketAddrV4;
use std::net::{Ipv4Addr, UdpSocket};

#[cfg(not(windows))]
use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};

use super::MOST_READ;

/// Random bytes in each ping: whoever answers has seen it.
const TOKEN: usize = 16;
/// Pings that may still be answered.
const PINGS_KEPT: usize = 8;

/// What a system without an ARP table to read (macOS, Windows) tells of an
/// address by the way: a ping to one that nobody has is refused.
#[derive(Default)]
struct Address {
    there: Option<bool>,
    /// Pings in a row that were not refused.
    taken: u8,
}

/// So many in a row, 2 s apart: while a system still asks for an address, it
/// takes pings to it as if somebody had it.
const TAKEN: u8 = 4;

impl Address {
    /// A ping was `taken`, or refused as nobody has the address. One that
    /// never was refused says nothing: it may be behind a router.
    fn asked(&mut self, taken: bool) {
        self.taken = if taken {
            self.taken.saturating_add(1)
        } else {
            0
        };
        if !taken {
            self.there = Some(false);
        } else if self.there.is_some() && self.taken >= TAKEN {
            self.there = Some(true);
        }
    }
}

/// Pings one address.
pub(super) struct Ping {
    interface: Ipv4Addr,
    to: Ipv4Addr,
    /// The last ones: their bytes, and when they left.
    asked: [([u8; TOKEN], i64); PINGS_KEPT],
    next: usize,
    /// Whether the system lets us.
    allowed: bool,
    address: Address,
    #[cfg(not(windows))]
    socket: Option<Socket>,
    /// Answers taken as the ping was sent: Windows waits for them there.
    #[cfg(windows)]
    answered: Option<i64>,
}

impl Ping {
    pub(super) fn new(interface: Ipv4Addr, to: Ipv4Addr) -> Ping {
        Ping {
            interface,
            to,
            asked: [([0; TOKEN], i64::MIN); PINGS_KEPT],
            next: 0,
            allowed: true,
            address: Address::default(),
            #[cfg(not(windows))]
            socket: None,
            #[cfg(windows)]
            answered: None,
        }
    }

    pub(super) fn allowed(&self) -> bool {
        self.allowed
    }

    /// Whether anybody has the address, as far as the pings sent tell:
    /// known on macOS and Windows only.
    pub(super) fn address(&self) -> Option<bool> {
        self.address.there
    }

    /// The bytes of the next ping, kept as asked at `now`; none without
    /// the system's random source, as anyone could answer it.
    fn token(&mut self, now: i64) -> Option<[u8; TOKEN]> {
        let mut token = [0u8; TOKEN];
        getrandom::fill(&mut token).ok()?;
        self.asked[self.next] = (token, now);
        self.next = (self.next + 1) % PINGS_KEPT;
        Some(token)
    }

    /// When the ping with these bytes left.
    #[cfg_attr(windows, allow(dead_code))]
    fn asked_at(&self, token: &[u8]) -> Option<i64> {
        self.asked
            .iter()
            .find(|(asked, at)| *at != i64::MIN && asked == token)
            .map(|(_, at)| *at)
    }
}

/// The echo request with `token`; its checksum filled in (Linux writes it
/// itself, and the identifier; macOS checks both).
#[cfg_attr(windows, allow(dead_code))]
fn echo(token: &[u8; TOKEN], sequence: u16) -> [u8; 8 + TOKEN] {
    let mut packet = [0u8; 8 + TOKEN];
    packet[0] = 8;
    packet[4..6].copy_from_slice(&token[..2]);
    packet[6..8].copy_from_slice(&sequence.to_be_bytes());
    packet[8..].copy_from_slice(token);
    let mut sum: u32 = packet
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u32::from(u16::from_be_bytes(*pair)))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    packet[2..4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    packet
}

/// The bytes an echo reply carries, if `datagram` is one, with its IP
/// header (macOS) or without (Linux).
#[cfg_attr(windows, allow(dead_code))]
fn echoed(datagram: &[u8]) -> Option<&[u8]> {
    let icmp = match datagram.first()? {
        head if head >> 4 == 4 => datagram.get(4 * (*head & 15) as usize..)?,
        _ => datagram,
    };
    if icmp.first_chunk::<2>()? != &[0, 0] {
        return None;
    }
    icmp.get(8..)
}

#[cfg(not(windows))]
impl Ping {
    fn open(&mut self) -> io::Result<&Socket> {
        if self.socket.is_none() {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
            socket.set_nonblocking(true)?;
            socket.bind(&SockAddr::from(SocketAddrV4::new(self.interface, 0)))?;
            self.socket = Some(socket);
        }
        self.socket
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
    }

    /// Sends one, if the system lets us; `now` is kept as its time.
    pub(super) fn send(&mut self, now: i64) {
        let Some(token) = self.token(now) else {
            return;
        };
        let (to, sequence) = (SocketAddrV4::new(self.to, 0), self.next as u16);
        let done = self
            .open()
            .and_then(|socket| socket.send_to(&echo(&token, sequence), &SockAddr::from(to)));
        match done {
            Ok(_) => {
                self.allowed = true;
                self.address.asked(true);
            }
            Err(error) => {
                self.allowed = !matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                ) && !matches!(
                    error.raw_os_error(),
                    Some(libc::EPROTONOSUPPORT | libc::EACCES | libc::EPERM)
                );
                // What macOS gives for an address ARP does not find.
                if cfg!(any(target_os = "macos", target_os = "ios"))
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::EHOSTDOWN | libc::EHOSTUNREACH)
                    )
                {
                    self.address.asked(false);
                }
                self.socket = None;
            }
        }
    }

    /// Calls `answered` with the time of each ping answered since the last
    /// look.
    pub(super) fn read(&mut self, mut answered: impl FnMut(i64)) {
        let Some(socket) = &self.socket else {
            return;
        };
        for _ in 0..MOST_READ {
            let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 128];
            let Ok((length, from)) = socket.recv_from(&mut buffer) else {
                break;
            };
            if from.as_socket_ipv4().map(|a| *a.ip()) != Some(self.to) {
                continue;
            }
            // SAFETY: the system wrote the first `length` bytes, and u8
            // and MaybeUninit<u8> are laid out alike.
            let datagram = unsafe {
                std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length.min(buffer.len()))
            };
            if let Some(at) = echoed(datagram).and_then(|token| self.asked_at(token)) {
                answered(at);
            }
        }
    }
}

#[cfg(windows)]
impl Ping {
    /// Sends one and waits for its answer, 300 ms at most (this thread has
    /// nothing else to do that cannot wait so long).
    pub(super) fn send(&mut self, now: i64) {
        use crate::windows::ping::{ping, Outcome};
        let Some(token) = self.token(now) else {
            return;
        };
        let outcome = ping(self.interface, self.to, &token, 300);
        self.address.asked(!matches!(outcome, Outcome::Unresolved));
        if matches!(outcome, Outcome::Answered) {
            self.answered = Some(now);
        }
    }

    pub(super) fn read(&mut self, mut answered: impl FnMut(i64)) {
        if let Some(at) = self.answered.take() {
            answered(at);
        }
    }
}

/// Lets a second socket have the port of `socket`, bound already. Not on
/// Windows, which wants that said before the first is bound.
#[cfg_attr(windows, allow(unused_variables))]
pub(super) fn share_port(socket: &UdpSocket) {
    #[cfg(not(windows))]
    let socket = SockRef::from(socket);
    #[cfg(not(windows))]
    let _ = socket.set_reuse_address(true);
    // macOS asks for this one, of both; on Linux it would join the two
    // into a group that shares what comes in.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let _ = socket.set_reuse_port(true);
}

/// Hears "port unreachable" for the stream's packets, on a socket beside
/// the one that sends them: the same local port, connected to where they
/// go, so that the system gives it their ICMP errors. It sends nothing. On
/// the sending socket itself such an error would be given in place of the
/// next packet, which is then lost.
///
/// Not on Windows (measured there): it gives the port to no second socket,
/// and the error to the one that sent. There it gave it on a read only, never in
/// place of a packet (Microsoft's documentation allows a send to have it: that
/// one is made again), and nothing else reads that socket.
#[cfg(not(windows))]
pub(super) struct Refusals {
    interface: Ipv4Addr,
    to: SocketAddrV4,
    socket: Option<(u16, UdpSocket)>,
}

/// Hears "port unreachable" for the stream's packets, on a second handle of
/// the socket that sends them.
#[cfg(windows)]
pub(super) struct Refusals(pub(super) Option<UdpSocket>);

#[cfg(windows)]
impl Refusals {
    /// Whether a refusal came since the last look. Windows does not say
    /// for which packet; the socket sends only this stream.
    pub(super) fn read(&mut self) -> bool {
        let socket = self.0.as_ref();
        socket.is_some_and(|socket| crate::windows::socket::refused(socket, MOST_READ))
    }
}

#[cfg(not(windows))]
impl Refusals {
    pub(super) fn new(interface: Ipv4Addr, to: SocketAddrV4) -> Refusals {
        Refusals {
            interface,
            to,
            socket: None,
        }
    }

    fn open(&self, port: u16) -> io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SockAddr::from(SocketAddrV4::new(self.interface, port)))?;
        socket.connect(&SockAddr::from(self.to))?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        linux::report_errors(&socket)?;
        Ok(socket.into())
    }

    /// Whether a refusal came since the last look, for the stream `ssrc`
    /// sent from `port` (0: not known yet).
    pub(super) fn read(&mut self, port: u16, ssrc: u32) -> bool {
        if port == 0 {
            return false;
        }
        if self.socket.as_ref().is_none_or(|(had, _)| *had != port) {
            self.socket = self.open(port).ok().map(|socket| (port, socket));
        }
        let Some((_, socket)) = &self.socket else {
            return false;
        };
        let mut refused = false;
        for _ in 0..MOST_READ {
            match Self::next(socket, *self.to.ip(), ssrc) {
                Some(found) => refused |= found,
                None => break,
            }
        }
        refused
    }

    /// The next thing that waits on `socket`: whether it is a refusal.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn next(socket: &UdpSocket, to: Ipv4Addr, ssrc: u32) -> Option<bool> {
        let found = linux::next_error(socket, to, ssrc);
        if found.is_none() {
            // What the peer sent back to the stream's port, if anything,
            // and the pending error of what was just read.
            let _ = socket.take_error();
            let mut buffer = [0u8; 16];
            while socket.recv(&mut buffer).is_ok() {}
        }
        found
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn next(socket: &UdpSocket, _: Ipv4Addr, _: u32) -> Option<bool> {
        let mut buffer = [0u8; 16];
        match socket.recv(&mut buffer) {
            Ok(_) => Some(false),
            Err(error) => match error.kind() {
                io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset => Some(true),
                _ => crate::net::is_datagram_error(&error).then_some(false),
            },
        }
    }
}

/// Whether anybody on the own network has an address, as the system's ARP
/// table says. The stream itself keeps the table fresh: the system asks
/// again for an address it sends to, and gives it up when nobody answers.
pub(super) struct Neighbours {
    interface: Ipv4Addr,
    to: Ipv4Addr,
}

impl Neighbours {
    pub(super) fn new(interface: Ipv4Addr, to: Ipv4Addr) -> Neighbours {
        Neighbours { interface, to }
    }

    /// `Some(false)`: asked for and not found. `None`: not on the own
    /// network, or not known. `pinged`: what the pings tell of it.
    pub(super) fn read(&self, pinged: Option<bool>) -> Option<bool> {
        #[cfg(target_os = "linux")]
        if let Ok(table) = std::fs::read_to_string("/proc/net/arp") {
            let device = crate::net::interfaces()
                .into_iter()
                .find(|(_, address)| *address == self.interface)?
                .0;
            return in_table(&table, self.to, &device);
        }
        let _ = (self.interface, self.to);
        pinged
    }
}

/// What `/proc/net/arp` says of `address` on the interface `device`:
/// complete, or asked for in vain. An entry set by hand (permanent) says
/// nothing.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn in_table(table: &str, address: Ipv4Addr, device: &str) -> Option<bool> {
    const COMPLETE: u32 = 2;
    const PERMANENT: u32 = 4;
    let mut found = None;
    for line in table.lines().skip(1) {
        let mut words = line.split_ascii_whitespace();
        if words.next().and_then(|w| w.parse().ok()) != Some(address)
            || line.split_ascii_whitespace().nth(5) != Some(device)
        {
            continue;
        }
        let Some(flags) = words
            .nth(1)
            .and_then(|w| w.strip_prefix("0x"))
            .and_then(|w| u32::from_str_radix(w, 16).ok())
        else {
            continue;
        };
        if flags & PERMANENT != 0 {
            continue;
        }
        found = Some(flags & COMPLETE != 0);
    }
    found
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use std::io;
    use std::net::{Ipv4Addr, UdpSocket};
    use std::os::fd::AsRawFd;

    use socket2::Socket;

    /// ICMP's destination unreachable, port unreachable.
    const UNREACHABLE: u8 = 3;
    const PORT: u8 = 3;

    /// Has the system queue ICMP errors with who sent them (`IP_RECVERR`).
    pub(super) fn report_errors(socket: &Socket) -> io::Result<()> {
        let on: libc::c_int = 1;
        // SAFETY: a live socket, and `on` is the int the option takes, for
        // its size.
        let done = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVERR,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if done != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The next error queued: whether `to` itself says that nothing
    /// listens on the port, for a packet of the stream `ssrc`. The machine
    /// quotes the packet, sometimes no further than its UDP header; what
    /// is there of its RTP header has to be ours.
    pub(super) fn next_error(socket: &UdpSocket, to: Ipv4Addr, ssrc: u32) -> Option<bool> {
        let mut quoted = [0u8; 64];
        let mut control = [0u64; 32];
        let mut iov = libc::iovec {
            iov_base: quoted.as_mut_ptr().cast(),
            iov_len: quoted.len(),
        };
        // SAFETY: a msghdr of zeros is a valid empty one.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        // SAFETY: `message` names buffers that live through the call, with
        // their sizes.
        let length = unsafe {
            libc::recvmsg(
                socket.as_raw_fd(),
                &mut message,
                libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
            )
        };
        if length < 0 {
            return None;
        }
        let quoted = &quoted[..(length as usize).min(quoted.len())];
        let ours = quoted
            .get(8..12)
            .is_none_or(|quoted| quoted == ssrc.to_be_bytes());
        let mut refused = false;
        // SAFETY: walks the control messages the kernel just wrote, with
        // the libc macros made for that, and reads each payload as the type
        // its level and type say, after checking its length: the error,
        // and behind it the address of who sent it.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                let size = std::mem::size_of::<(libc::sock_extended_err, libc::sockaddr_in)>();
                #[allow(clippy::unnecessary_cast)]
                if (*header).cmsg_level == libc::IPPROTO_IP
                    && (*header).cmsg_type == libc::IP_RECVERR
                    && (*header).cmsg_len as usize >= libc::CMSG_LEN(size as _) as usize
                {
                    let data = libc::CMSG_DATA(header).cast::<libc::sock_extended_err>();
                    let error = std::ptr::read_unaligned(data);
                    let from = std::ptr::read_unaligned(data.add(1).cast::<libc::sockaddr_in>());
                    refused |= error.ee_origin == libc::SO_EE_ORIGIN_ICMP
                        && (error.ee_type, error.ee_code) == (UNREACHABLE, PORT)
                        && Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)) == to;
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        Some(refused && ours)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_echo_has_a_right_checksum_and_its_answer_is_read() {
        let token = *b"0123456789abcdef";
        let request = echo(&token, 7);
        let sum: u32 = request
            .chunks(2)
            .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
            .sum();
        assert_eq!((sum & 0xffff) + (sum >> 16), 0xffff);
        // A request is no answer.
        assert_eq!(echoed(&request), None);
        let mut reply = request;
        reply[0] = 0;
        assert_eq!(echoed(&reply), Some(&token[..]));
        let mut with_header = vec![0x45; 20];
        with_header.extend(reply);
        assert_eq!(echoed(&with_header), Some(&token[..]));
        for cut in 0..reply.len() {
            let _ = echoed(&reply[..cut]);
        }
        for cut in 0..with_header.len() {
            let _ = echoed(&with_header[..cut]);
        }
        assert_eq!(echoed(&[]), None);
    }

    #[test]
    fn an_answer_counts_for_the_ping_it_repeats_only() {
        let mut ping = Ping::new(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST);
        assert_eq!(ping.asked_at(&[0; TOKEN]), None);
        let first = ping.token(5).unwrap();
        let second = ping.token(6).unwrap();
        assert_eq!(ping.asked_at(&second), Some(6));
        assert_eq!(ping.asked_at(&first), Some(5));
        assert_eq!(ping.asked_at(&first[..8]), None);
        for n in 0..PINGS_KEPT as i64 {
            ping.token(n);
        }
        assert_eq!(ping.asked_at(&first), None);
    }

    #[test]
    fn an_address_is_there_again_once_pings_to_it_are_taken_for_a_while() {
        let mut address = Address::default();
        for _ in 0..100 {
            address.asked(true);
        }
        assert_eq!(address.there, None, "never refused: not known");
        address.asked(false);
        assert_eq!(address.there, Some(false));
        for _ in 0..3 {
            address.asked(true);
            assert_eq!(address.there, Some(false), "still asked for");
        }
        address.asked(false);
        for _ in 0..4 {
            address.asked(true);
        }
        assert_eq!(address.there, Some(true));
        address.asked(false);
        assert_eq!(address.there, Some(false));
    }

    #[test]
    fn the_arp_table_is_read_as_linux_writes_it() {
        let table = "\
IP address       HW type     Flags       HW address            Mask     Device
192.0.2.1        0x1         0x2         02:00:00:00:00:01     *        eth0
192.0.2.2        0x1         0x0         00:00:00:00:00:00     *        eth0
192.0.2.3        0x1         0x6         02:00:00:00:00:03     *        eth0
192.0.2.4        0x1         0x0         00:00:00:00:00:00     *        eth0
192.0.2.4        0x1         0x2         02:00:00:00:00:04     *        eth1
broken
192.0.2.5        0x1
";
        let on = |last: u8, device| in_table(table, Ipv4Addr::new(192, 0, 2, last), device);
        let said = |last: u8| on(last, "eth0");
        assert_eq!(said(1), Some(true));
        assert_eq!(said(2), Some(false));
        assert_eq!(said(3), None);
        // Each card for itself.
        assert_eq!(said(4), Some(false));
        assert_eq!(on(4, "eth1"), Some(true));
        assert_eq!(on(1, "eth1"), None);
        assert_eq!(said(5), None);
        assert_eq!(said(20), None);
    }

    /// On loopback a closed port refuses, at once; an open one does not,
    /// and the socket that sends is never given the error.
    #[test]
    #[cfg(not(windows))]
    fn a_closed_port_is_heard_beside_the_sending_socket() {
        let here = Ipv4Addr::LOCALHOST;
        let open = UdpSocket::bind((here, 0)).unwrap();
        let closed = crate::keepalive::tests::two_ports();
        let media = UdpSocket::bind((here, 0)).unwrap();
        share_port(&media);
        let port = media.local_addr().unwrap().port();
        let mut packet = [0u8; 60];
        packet[8..12].copy_from_slice(&7u32.to_be_bytes());
        for (to, ssrc, want) in [
            (closed, 7, true),
            (open.local_addr().unwrap().port(), 7, false),
            // The packet refused is not of this stream: only Linux quotes it.
            (
                closed,
                8,
                !cfg!(any(target_os = "linux", target_os = "android")),
            ),
        ] {
            let mut refusals = Refusals::new(here, SocketAddrV4::new(here, to));
            assert!(!refusals.read(port, ssrc));
            for _ in 0..20 {
                // Never an error of the packet before.
                assert_eq!(media.send_to(&packet, (here, to)).unwrap(), 60);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(refusals.read(port, ssrc), want, "{to} {ssrc}");
            assert!(!refusals.read(port, ssrc), "read once");
        }
    }
}
