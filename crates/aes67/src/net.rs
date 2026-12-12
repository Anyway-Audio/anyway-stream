//! Sockets and the two system clocks.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// DSCP for media packets (AF41), as AES67 recommends.
pub const DSCP_MEDIA: u8 = 34;
/// DSCP for PTP event packets (EF), as AES67 recommends.
pub const DSCP_CLOCK: u8 = 46;

/// TAI is ahead of UTC by this many seconds (unchanged since 2017).
pub const TAI_OFFSET_S: i64 = 37;

/// This machine's monotonic clock, in nanoseconds since first use.
pub fn local_now_ns() -> i64 {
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
