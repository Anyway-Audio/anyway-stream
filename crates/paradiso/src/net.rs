//! Sockets and the two system clocks.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// DSCP for media packets (AF41), as AES67 recommends.
pub const DSCP_MEDIA: u8 = 34;
/// DSCP for PTP event packets (EF), as AES67 recommends.
pub const DSCP_CLOCK: u8 = 46;

/// TAI is ahead of UTC by this many seconds (unchanged since 2017).
pub const TAI_OFFSET_S: i64 = 37;

/// This machine's monotonic clock, in nanoseconds. Only differences mean
/// anything. On macOS it is the uptime clock, the one the kernel stamps
/// received packets with, so those stamps can be used as they are.
#[cfg(target_os = "macos")]
pub fn local_now_ns() -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec; this clock always exists on macOS.
    unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut time) };
    time.tv_sec * 1_000_000_000 + time.tv_nsec
}

/// This machine's monotonic clock, in nanoseconds since first use.
#[cfg(not(target_os = "macos"))]
pub fn local_now_ns() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as i64
}

/// The system clock expressed on the PTP timescale. Only as good as the
/// system clock; for use when no PTP master is present.
pub fn system_tai_ns() -> i64 {
    let utc = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    utc.as_nanos() as i64 + TAI_OFFSET_S * 1_000_000_000
}

/// Sleeps until the local clock reads `deadline_ns`.
pub fn sleep_until(deadline_ns: i64) {
    let now = local_now_ns();
    if deadline_ns > now {
        std::thread::sleep(Duration::from_nanos((deadline_ns - now) as u64));
    }
}

/// The IPv4 interfaces that are up, without loopback: (name, address).
pub fn interfaces() -> Vec<(String, Ipv4Addr)> {
    let mut found = Vec::new();
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        if interface.is_loopback() {
            continue;
        }
        if let std::net::IpAddr::V4(address) = interface.ip() {
            if !address.is_link_local() {
                found.push((interface.name.clone(), address));
            }
        }
    }
    found
}

/// Opens a socket receiving datagrams sent to `destination:port`, joining
/// the group on `interface` when the destination is multicast.
///
/// With `bind_group`, a multicast socket is bound to the group address so
/// it hears that group only; without it the socket hears everything sent
/// to the port, and can also be used to send.
pub fn open_receiver(
    destination: Ipv4Addr,
    port: u16,
    interface: Ipv4Addr,
    bind_group: bool,
) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    let bind_to = if destination.is_multicast() && bind_group && cfg!(unix) {
        destination
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    socket.bind(&SockAddr::from(SocketAddrV4::new(bind_to, port)))?;
    if destination.is_multicast() {
        socket.join_multicast_v4(&destination, &interface)?;
    }
    let _ = socket.set_recv_buffer_size(1 << 20);
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    Ok(socket.into())
}

/// Opens a socket for sending multicast out of `interface`.
pub fn open_sender(interface: Ipv4Addr, ttl: u32, dscp: u8) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SockAddr::from(SocketAddrV4::new(interface, 0)))?;
    configure_sending(&socket, interface, ttl, dscp)?;
    Ok(socket.into())
}

pub(crate) fn configure_sending(
    socket: &Socket,
    interface: Ipv4Addr,
    ttl: u32,
    dscp: u8,
) -> io::Result<()> {
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_ttl_v4(ttl)?;
    socket.set_multicast_loop_v4(true)?;
    // Marking is best effort: some systems refuse it without privileges.
    let _ = socket.set_tos((dscp as u32) << 2);
    Ok(())
}

/// True for the errors a socket read returns when its timeout passes.
pub fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// A received datagram and when it arrived.
#[derive(Debug, Clone, Copy)]
pub struct Received {
    pub length: usize,
    /// Arrival on the [`local_now_ns`] clock.
    pub arrival_ns: i64,
    /// True when the kernel stamped the arrival; false when the time was
    /// read after the receive call returned, which is later and noisier by
    /// however long this thread took to wake.
    pub kernel_stamped: bool,
}

/// Asks the kernel to stamp each datagram on arrival. Returns whether it
/// agreed. Without this, [`recv_timestamped`] still works, less precisely.
pub fn enable_rx_timestamps(socket: &UdpSocket) -> bool {
    stamps::enable(socket)
}

/// Receives one datagram with its arrival time.
pub fn recv_timestamped(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
    stamps::recv(socket, buf)
}

#[cfg(unix)]
mod stamps {
    use super::{local_now_ns, Received};
    use std::io;
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    /// A stamp older than this, or from the future, is not believed.
    const MAX_AGE_NS: i64 = 1_000_000_000;

    #[cfg(target_os = "macos")]
    mod platform {
        /// Not in the `libc` crate: a `u64` of `mach_absolute_time` ticks.
        const SCM_TIMESTAMP_MONOTONIC: libc::c_int = 0x04;
        pub const OPTION: libc::c_int = libc::SO_TIMESTAMP_MONOTONIC;

        /// Nanoseconds per tick as a fraction, fetched once.
        fn timebase() -> (u64, u64) {
            #[repr(C)]
            struct Timebase {
                numer: u32,
                denom: u32,
            }
            extern "C" {
                fn mach_timebase_info(info: *mut Timebase) -> i32;
            }
            static TIMEBASE: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
            *TIMEBASE.get_or_init(|| {
                let mut info = Timebase { numer: 1, denom: 1 };
                // SAFETY: fills in one small structure.
                unsafe { mach_timebase_info(&mut info) };
                (info.numer.max(1) as u64, info.denom.max(1) as u64)
            })
        }

        /// The arrival time a control message carries, on the local clock.
        ///
        /// # Safety
        /// `data` must point at the payload of a control message of the
        /// given level and type.
        pub unsafe fn decode(
            level: libc::c_int,
            kind: libc::c_int,
            data: *const u8,
            _now_ns: i64,
        ) -> Option<i64> {
            if level != libc::SOL_SOCKET || kind != SCM_TIMESTAMP_MONOTONIC {
                return None;
            }
            let ticks = std::ptr::read_unaligned(data as *const u64);
            let (numer, denom) = timebase();
            // The uptime clock is these same ticks in nanoseconds.
            Some((ticks as u128 * numer as u128 / denom as u128) as i64)
        }
    }

    #[cfg(not(target_os = "macos"))]
    mod platform {
        pub const OPTION: libc::c_int = libc::SO_TIMESTAMPNS;

        /// The arrival time a control message carries, on the local clock.
        /// The kernel stamps with the wall clock, so the stamp's age on
        /// that clock is taken off the local clock's reading.
        ///
        /// # Safety
        /// `data` must point at the payload of a control message of the
        /// given level and type.
        pub unsafe fn decode(
            level: libc::c_int,
            kind: libc::c_int,
            data: *const u8,
            now_ns: i64,
        ) -> Option<i64> {
            if level != libc::SOL_SOCKET || kind != libc::SCM_TIMESTAMPNS {
                return None;
            }
            let stamp = std::ptr::read_unaligned(data as *const libc::timespec);
            let mut wall = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            libc::clock_gettime(libc::CLOCK_REALTIME, &mut wall);
            let age = (wall.tv_sec as i64 - stamp.tv_sec as i64) * 1_000_000_000
                + (wall.tv_nsec as i64 - stamp.tv_nsec as i64);
            Some(now_ns - age)
        }
    }

    pub fn enable(socket: &UdpSocket) -> bool {
        let on: libc::c_int = 1;
        // SAFETY: sets one integer option on a socket this process owns.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                platform::OPTION,
                &on as *const _ as *const libc::c_void,
                std::mem::size_of_val(&on) as libc::socklen_t,
            )
        };
        result == 0
    }

    pub fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
        // Room for the stamp's control message, aligned for its header.
        let mut control = [0u64; 16];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        // SAFETY: an all-zero msghdr is valid; the pointers set below
        // outlive the call, and the kernel writes within the given lengths.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        message.msg_controllen = std::mem::size_of_val(&control) as _;

        // SAFETY: as above.
        let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        let now = local_now_ns();

        let mut stamp = None;
        // SAFETY: walks the control messages the kernel just wrote into
        // `control`, using the libc macros made for that.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                let found = platform::decode(
                    (*header).cmsg_level,
                    (*header).cmsg_type,
                    libc::CMSG_DATA(header),
                    now,
                );
                stamp = stamp.or(found);
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        let stamp = stamp.filter(|&at| at <= now && now - at < MAX_AGE_NS);
        Ok(Received {
            length: length as usize,
            arrival_ns: stamp.unwrap_or(now),
            kernel_stamped: stamp.is_some(),
        })
    }
}

#[cfg(not(unix))]
mod stamps {
    use super::{local_now_ns, Received};
    use std::io;
    use std::net::UdpSocket;

    pub fn enable(_socket: &UdpSocket) -> bool {
        false
    }

    pub fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
        let (length, _) = socket.recv_from(buf)?;
        Ok(Received {
            length,
            arrival_ns: local_now_ns(),
            kernel_stamped: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn a_received_datagram_carries_a_believable_arrival_time() {
        let receiver = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let stamped = enable_rx_timestamps(&receiver);
        let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();

        let before = local_now_ns();
        sender
            .send_to(b"hello", receiver.local_addr().unwrap())
            .unwrap();
        // Read late on purpose: the stamp should say when it arrived, not
        // when it was read.
        std::thread::sleep(Duration::from_millis(30));
        let mut buf = [0u8; 16];
        let received = recv_timestamped(&receiver, &mut buf).unwrap();
        let after = local_now_ns();

        assert_eq!(&buf[..received.length], b"hello");
        assert!(received.arrival_ns >= before && received.arrival_ns <= after);
        assert_eq!(received.kernel_stamped, stamped);
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(stamped, "this system should stamp arrivals");
            let late_by = received.arrival_ns - before;
            assert!(late_by < 10_000_000, "stamp is {late_by} ns after sending");
        }
    }

    #[test]
    fn a_quiet_socket_times_out() {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let error = recv_timestamped(&socket, &mut [0u8; 16]).unwrap_err();
        assert!(is_timeout(&error));
    }
}
