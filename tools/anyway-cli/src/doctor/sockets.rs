// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Receiving a datagram with its sender and the DSCP it arrived with
//! (`IP_RECVTOS`), where the system gives it, and listening for IGMP on
//! a raw socket.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};

/// Asks the system to give each datagram's type-of-service byte. Returns
/// whether it agreed: Linux and macOS do; elsewhere false.
pub(crate) fn enable_tos(socket: &UdpSocket) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let on: libc::c_int = 1;
        // SAFETY: a live socket, and an int option of its size.
        let done = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVTOS,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        done == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = socket;
        false
    }
}

/// Receives one datagram: its length, the sender's IPv4 address, and its
/// DSCP when [`enable_tos`] was agreed to.
pub(crate) fn recv(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(usize, Option<Ipv4Addr>, Option<u8>)> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: all-zero is a valid sockaddr_in and msghdr.
        let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // Room for a few control messages, aligned for cmsghdr.
        let mut control = [0u64; 16];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_name = (&mut from as *mut libc::sockaddr_in).cast();
        msg.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        // SAFETY: msg points at live buffers of the sizes given.
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let source = (msg.msg_namelen as usize >= std::mem::size_of::<libc::sockaddr_in>()
            && from.sin_family as libc::c_int == libc::AF_INET)
            .then(|| Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)));
        let mut tos = None;
        // Linux gives IP_TOS; macOS gives IP_RECVTOS.
        #[cfg(target_os = "linux")]
        let wanted = libc::IP_TOS;
        #[cfg(target_os = "macos")]
        let wanted = libc::IP_RECVTOS;
        // SAFETY: walks the control messages the system wrote into
        // `control`, within msg_controllen.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::IPPROTO_IP && (*cmsg).cmsg_type == wanted {
                    tos = Some(*libc::CMSG_DATA(cmsg));
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        Ok((n as usize, source, tos.map(|t| t >> 2)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let (n, from) = socket.recv_from(buf)?;
        let source = match from {
            std::net::SocketAddr::V4(v4) => Some(*v4.ip()),
            std::net::SocketAddr::V6(_) => None,
        };
        Ok((n, source, None))
    }
}

/// A raw socket that hears IGMP, on Linux and macOS: `Err` with
/// `PermissionDenied` without root (or CAP_NET_RAW).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn igmp_socket() -> io::Result<socket2::Socket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(
        Domain::IPV4,
        Type::RAW,
        Some(Protocol::from(super::igmp::PROTOCOL)),
    )?;
    socket.set_read_timeout(Some(std::time::Duration::from_millis(100)))?;
    Ok(socket)
}
