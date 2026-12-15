// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The driver's one socket: the options it is opened with (a
//! [`SocketPlan`], plain data, checked by unit tests without sending
//! anything), joining and leaving the group, choosing the interface a
//! packet leaves on, and receiving with the interface a packet came in on.
//!
//! The only `unsafe` code of the crate is here, each block for a socket
//! option or call that `socket2` does not offer.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use std::net::UdpSocket;

use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};

use crate::sd::{IfIndex, MDNS_GROUP_V4, MDNS_PORT};

/// The IP time to live of every packet sent on a real network, multicast
/// and unicast alike (RFC 6762 §11).
pub const LINK_TTL: u32 = 255;

/// What the socket is opened with. Built by [`SocketPlan::production`]
/// (port 5353, group 224.0.0.251, time to live 255) or, for tests,
/// [`SocketPlan::loopback_test`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SocketPlan {
    /// Where the socket is bound.
    pub bind: SocketAddrV4,
    /// The group joined on each interface, and where multicast is sent.
    pub group: Ipv4Addr,
    /// The port bound, and sent to.
    pub port: u16,
    /// `IP_MULTICAST_TTL`.
    pub multicast_ttl: u32,
    /// `IP_TTL`, for unicast replies.
    pub unicast_ttl: u32,
    /// `IP_MULTICAST_LOOP`: on, so that responders on this machine (ours
    /// included) hear what is sent.
    pub multicast_loop: bool,
    /// `SO_REUSEADDR`.
    pub reuse_address: bool,
    /// `SO_REUSEPORT` (Unix only).
    pub reuse_port: bool,
    /// `IP_MULTICAST_ALL` (Linux only): off, so that the socket hears
    /// only the groups it joined itself, on the interfaces it joined
    /// them on.
    pub multicast_all: Option<bool>,
    /// `IP_PKTINFO`: each packet says the interface it came in on and
    /// the address it was sent to.
    pub packet_info: bool,
    /// Loopback only: unicast is sent to loopback addresses only, and
    /// only loopback interfaces are used.
    pub loopback_only: bool,
}

impl SocketPlan {
    /// The real thing: port 5353, group 224.0.0.251, time to live 255,
    /// shared with the system's responder.
    ///
    /// On Linux the socket is bound to the group address, so that no
    /// unicast packet to port 5353 is delivered to it: such packets go to
    /// one socket of those sharing the port, and the system's responder
    /// should have them (RFC 6762 §15's hazard). The kernel sends from
    /// the interface's own address all the same. Elsewhere it is bound to
    /// 0.0.0.0, as other responders on macOS are: binding a BSD socket to
    /// a multicast address and sending from it is not done here, since
    /// its source address could not be checked here.
    pub fn production() -> Self {
        let bind = if cfg!(target_os = "linux") {
            MDNS_GROUP_V4
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        SocketPlan {
            bind: SocketAddrV4::new(bind, MDNS_PORT),
            group: MDNS_GROUP_V4,
            port: MDNS_PORT,
            multicast_ttl: LINK_TTL,
            unicast_ttl: LINK_TTL,
            multicast_loop: true,
            reuse_address: true,
            reuse_port: cfg!(unix),
            multicast_all: cfg!(target_os = "linux").then_some(false),
            packet_info: cfg!(unix),
            loopback_only: false,
        }
    }

    /// For tests: `group` and `port` instead of multicast DNS's own, a
    /// multicast time to live of 0 (the packet is looped back to this
    /// machine's sockets and never transmitted), loopback interfaces
    /// only, and unicast to loopback addresses only (time to live 1,
    /// the least `IP_TTL` takes).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn loopback_test(group: Ipv4Addr, port: u16) -> Self {
        let bind = if cfg!(target_os = "linux") {
            group
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        SocketPlan {
            bind: SocketAddrV4::new(bind, port),
            group,
            port,
            multicast_ttl: 0,
            unicast_ttl: 1,
            loopback_only: true,
            ..SocketPlan::production()
        }
    }

    /// Where a packet the state machines address to `to` really goes:
    /// multicast DNS's group and port become the plan's (the same, but
    /// for tests). `None` if it may not be sent: an IPv6 address, another
    /// group, or, loopback only, a unicast address off this machine.
    pub fn destination(&self, to: SocketAddr) -> Option<SocketAddrV4> {
        let SocketAddr::V4(to) = to else {
            return None;
        };
        let port = if to.port() == MDNS_PORT {
            self.port
        } else {
            to.port()
        };
        let ip = if *to.ip() == MDNS_GROUP_V4 {
            self.group
        } else if to.ip().is_multicast() {
            return None;
        } else {
            *to.ip()
        };
        if self.loopback_only && !ip.is_multicast() && !ip.is_loopback() {
            return None;
        }
        Some(SocketAddrV4::new(ip, port))
    }

    /// The source a packet heard on the plan's port is shown to the
    /// state machines with: from the plan's port it is from 5353 (the
    /// same, but for tests).
    pub fn source(&self, from: SocketAddrV4) -> SocketAddr {
        let port = if from.port() == self.port {
            MDNS_PORT
        } else {
            from.port()
        };
        SocketAddr::V4(SocketAddrV4::new(*from.ip(), port))
    }

    /// Opens and binds the socket with these options.
    pub fn open(&self) -> io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(self.reuse_address)?;
        #[cfg(unix)]
        if self.reuse_port {
            socket.set_reuse_port(true)?;
        }
        #[cfg(target_os = "linux")]
        if let Some(all) = self.multicast_all {
            socket.set_multicast_all_v4(all)?;
        }
        socket.set_multicast_loop_v4(self.multicast_loop)?;
        socket.set_multicast_ttl_v4(self.multicast_ttl)?;
        socket.set_ttl(self.unicast_ttl)?;
        if self.packet_info {
            sys::enable_packet_info(&SockRef::from(&socket))?;
        }
        let _ = socket.set_recv_buffer_size(1 << 18);
        socket.bind(&SockAddr::from(self.bind))?;
        Ok(socket.into())
    }
}

/// Joins `group` on the interface `index`, whose IPv4 address is
/// `address`: by index on Linux, by address elsewhere.
pub fn join(
    socket: &UdpSocket,
    group: Ipv4Addr,
    index: IfIndex,
    address: Ipv4Addr,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = address;
        SockRef::from(socket)
            .join_multicast_v4_n(&group, &socket2::InterfaceIndexOrAddress::Index(index.0))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = index;
        socket.join_multicast_v4(&group, &address)
    }
}

/// Leaves `group` on the interface, as [`join`] joined it.
pub fn leave(
    socket: &UdpSocket,
    group: Ipv4Addr,
    index: IfIndex,
    address: Ipv4Addr,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = address;
        SockRef::from(socket)
            .leave_multicast_v4_n(&group, &socket2::InterfaceIndexOrAddress::Index(index.0))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = index;
        socket.leave_multicast_v4(&group, &address)
    }
}

/// Makes multicast leave on the interface `index` (`IP_MULTICAST_IF`):
/// by index on Linux (`ip_mreqn`), by its address elsewhere.
pub fn send_on(socket: &UdpSocket, index: IfIndex, address: Ipv4Addr) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = address;
        sys::multicast_if_index(socket, index)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = index;
        SockRef::from(socket).set_multicast_if_v4(&address)
    }
}

/// A packet received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Received {
    pub length: usize,
    pub from: SocketAddrV4,
    /// The interface it came in on (`IP_PKTINFO`), where the system says.
    pub interface: Option<IfIndex>,
    /// The address it was sent to (`IP_PKTINFO`), where the system says.
    pub destination: Option<Ipv4Addr>,
    /// Longer than the buffer: cut short.
    pub truncated: bool,
}

/// Receives one packet, waiting at most `wait`. `Ok(None)` when the wait
/// ends with nothing, or for a packet not from IPv4.
pub fn receive(socket: &UdpSocket, buf: &mut [u8], wait: Duration) -> io::Result<Option<Received>> {
    socket.set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
    match sys::receive(socket, buf) {
        Ok(received) => Ok(received),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod sys {
    use super::Received;
    use crate::sd::IfIndex;
    use socket2::SockRef;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
    use std::os::fd::AsRawFd;

    /// `IP_PKTINFO` on: each packet comes with an `in_pktinfo` (Linux
    /// and macOS both have it: interface index and destination address).
    pub fn enable_packet_info(socket: &SockRef<'_>) -> io::Result<()> {
        let on: libc::c_int = 1;
        // SAFETY: sets one integer option on a socket this process owns;
        // the pointer and length are those of `on`, which outlives the
        // call.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                &on as *const libc::c_int as *const libc::c_void,
                core::mem::size_of_val(&on) as libc::socklen_t,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// `IP_MULTICAST_IF` with an `ip_mreqn` naming the interface by index
    /// (Linux, ip(7)): `socket2` sets it by address only, and two
    /// interfaces may hold one address.
    #[cfg(target_os = "linux")]
    pub fn multicast_if_index(socket: &UdpSocket, index: IfIndex) -> io::Result<()> {
        let request = libc::ip_mreqn {
            imr_multiaddr: libc::in_addr { s_addr: 0 },
            imr_address: libc::in_addr { s_addr: 0 },
            imr_ifindex: index.0 as libc::c_int,
        };
        // SAFETY: sets one option on a socket this process owns, with a
        // pointer to and the size of an `ip_mreqn` that outlives the call,
        // as ip(7) documents for IP_MULTICAST_IF.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_MULTICAST_IF,
                &request as *const libc::ip_mreqn as *const libc::c_void,
                core::mem::size_of_val(&request) as libc::socklen_t,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// One `recvmsg`, reading the sender, the `in_pktinfo` control
    /// message and whether the packet was cut short.
    pub fn receive(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Option<Received>> {
        // Room for an in_pktinfo control message and more, aligned for
        // the control message header.
        let mut control = [0u64; 16];
        // SAFETY: an all-zero sockaddr_in is a valid value; the kernel
        // writes the sender's address into it, within the length given.
        let mut name: libc::sockaddr_in = unsafe { core::mem::zeroed() };
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        // SAFETY: an all-zero msghdr is a valid value; every pointer set
        // below points at a local that outlives the call, and each length
        // is that of what it points at.
        let mut message: libc::msghdr = unsafe { core::mem::zeroed() };
        message.msg_name = &mut name as *mut libc::sockaddr_in as *mut libc::c_void;
        message.msg_namelen = core::mem::size_of_val(&name) as libc::socklen_t;
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        message.msg_controllen = core::mem::size_of_val(&control) as _;

        // SAFETY: `message` is set up as above; the kernel writes only
        // within the buffers and lengths it describes.
        let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut interface = None;
        let mut destination = None;
        // SAFETY: walks the control messages the kernel has just written
        // into `control`, with the libc macros made for it, which stay
        // within `msg_controllen`; an IP_PKTINFO payload is an
        // `in_pktinfo` (ip(7); netinet/in.h on macOS), read unaligned.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                if (*header).cmsg_level == libc::IPPROTO_IP
                    && (*header).cmsg_type == libc::IP_PKTINFO
                {
                    let info = core::ptr::read_unaligned(
                        libc::CMSG_DATA(header) as *const libc::in_pktinfo
                    );
                    interface = Some(IfIndex(info.ipi_ifindex as u32));
                    destination = Some(Ipv4Addr::from(u32::from_be(info.ipi_addr.s_addr)));
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        let from_ipv4 = message.msg_namelen as usize >= core::mem::size_of_val(&name)
            && name.sin_family as libc::c_int == libc::AF_INET;
        if !from_ipv4 {
            return Ok(None);
        }
        Ok(Some(Received {
            length: (length as usize).min(buf.len()),
            from: SocketAddrV4::new(
                Ipv4Addr::from(u32::from_be(name.sin_addr.s_addr)),
                u16::from_be(name.sin_port),
            ),
            interface,
            destination,
            truncated: message.msg_flags & libc::MSG_TRUNC != 0,
        }))
    }
}

#[cfg(not(unix))]
mod sys {
    use super::Received;
    use socket2::SockRef;
    use std::io;
    use std::net::{SocketAddr, UdpSocket};

    pub fn enable_packet_info(_socket: &SockRef<'_>) -> io::Result<()> {
        Ok(())
    }

    /// Without `IP_PKTINFO`: neither the interface nor the destination
    /// is known (the driver then takes packets only while it uses one
    /// interface, and checks the source's subnet).
    pub fn receive(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Option<Received>> {
        let (length, from) = socket.recv_from(buf)?;
        let SocketAddr::V4(from) = from else {
            return Ok(None);
        };
        Ok(Some(Received {
            length,
            from,
            interface: None,
            destination: None,
            truncated: false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_plan_is_multicast_dns_on_the_link() {
        let plan = SocketPlan::production();
        assert_eq!(plan.port, 5353);
        assert_eq!(plan.group, Ipv4Addr::new(224, 0, 0, 251));
        assert_eq!(plan.bind.port(), 5353);
        // RFC 6762 §11: 255, multicast and unicast.
        assert_eq!(plan.multicast_ttl, 255);
        assert_eq!(plan.unicast_ttl, 255);
        assert!(plan.multicast_loop);
        assert!(plan.reuse_address);
        assert!(!plan.loopback_only);
        if cfg!(target_os = "linux") {
            assert_eq!(*plan.bind.ip(), Ipv4Addr::new(224, 0, 0, 251));
            assert_eq!(plan.multicast_all, Some(false));
        } else {
            assert_eq!(*plan.bind.ip(), Ipv4Addr::UNSPECIFIED);
            assert_eq!(plan.multicast_all, None);
        }
        if cfg!(unix) {
            assert!(plan.reuse_port && plan.packet_info);
        }
    }

    #[test]
    fn the_real_plan_sends_where_the_state_machines_say() {
        let plan = SocketPlan::production();
        let group = SocketAddr::from((MDNS_GROUP_V4, MDNS_PORT));
        assert_eq!(
            plan.destination(group),
            Some(SocketAddrV4::new(MDNS_GROUP_V4, MDNS_PORT))
        );
        let legacy = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 7), 40000));
        assert_eq!(
            plan.destination(legacy),
            Some(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 40000))
        );
        let other_group = SocketAddr::from((Ipv4Addr::new(239, 1, 2, 3), MDNS_PORT));
        assert_eq!(plan.destination(other_group), None);
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, MDNS_PORT));
        assert_eq!(plan.destination(v6), None);
        let from = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 5353);
        assert_eq!(plan.source(from), SocketAddr::V4(from));
    }

    #[test]
    fn the_test_plan_stays_on_this_machine() {
        let group = Ipv4Addr::new(239, 255, 83, 1);
        let plan = SocketPlan::loopback_test(group, 47001);
        assert_eq!(plan.multicast_ttl, 0);
        assert!(plan.loopback_only);
        assert!(plan.multicast_loop);
        assert_eq!(plan.bind.port(), 47001);
        // The state machines' group and port become the test's...
        assert_eq!(
            plan.destination(SocketAddr::from((MDNS_GROUP_V4, MDNS_PORT))),
            Some(SocketAddrV4::new(group, 47001))
        );
        // ...unicast goes to loopback only...
        assert_eq!(
            plan.destination(SocketAddr::from((Ipv4Addr::LOCALHOST, MDNS_PORT))),
            Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47001))
        );
        assert_eq!(
            plan.destination(SocketAddr::from((Ipv4Addr::new(192, 0, 2, 7), 5353))),
            None
        );
        // ...and what comes from the test's port is from 5353 to them.
        let from = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47001);
        assert_eq!(
            plan.source(from),
            SocketAddr::from((Ipv4Addr::LOCALHOST, MDNS_PORT))
        );
    }
}
