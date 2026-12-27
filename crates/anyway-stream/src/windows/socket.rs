// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! UDP sockets on Windows. Reading what is queued without waiting, as
//! Windows has no `MSG_DONTWAIT`: `WSAPoll` says whether something is
//! there, and a read made only then cannot wait.
//! The socket's blocking mode, shared with every thread that uses it, is
//! left alone. And the two read errors that are one datagram's, not the
//! socket's (WSAEMSGSIZE, WSAECONNRESET), and turning the second off, or
//! on for a sender whose refused ports are asked for.
//!
//! Its tests pass on one real Windows 11 machine (2026-12-16), on
//! loopback; never run on a real network.

use std::io;
use std::net::UdpSocket;
use std::os::windows::io::AsRawSocket;
use std::time::Duration;

use windows_sys::Win32::Networking::WinSock::{
    setsockopt, WSAGetLastError, WSAIoctl, WSAPoll, IPPROTO_IP, IP_MTU_DISCOVER, IP_PMTUDISC_PROBE,
    POLLERR, POLLRDNORM, SIO_UDP_CONNRESET, SOCKET, SOCKET_ERROR, WSAECONNRESET, WSAEMSGSIZE,
    WSAPOLLFD,
};

/// Why a read failed for one datagram, not for the socket: the read is
/// to be made again at once, with no pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DatagramError {
    /// WSAEMSGSIZE (10040): a datagram longer than the buffer. Windows
    /// fills the buffer with its start and discards the rest; the read
    /// reports an error, not a length.
    TooLong,
    /// WSAECONNRESET (10054): an ICMP port-unreachable for a datagram
    /// this socket sent earlier, reported on a later read. Not expected
    /// once [`ignore_port_unreachable`] has been called.
    PortUnreachable,
}

/// What `error`, from a read of a UDP socket, says about one datagram.
pub(crate) fn datagram_error(error: &io::Error) -> Option<DatagramError> {
    match error.raw_os_error() {
        Some(WSAEMSGSIZE) => Some(DatagramError::TooLong),
        Some(WSAECONNRESET) => Some(DatagramError::PortUnreachable),
        _ => None,
    }
}

/// Turns `SIO_UDP_CONNRESET` off on `socket`: an ICMP port-unreachable
/// answering one of its sends is then no longer reported as WSAECONNRESET
/// on a later read, which would otherwise look like a broken socket.
pub(crate) fn ignore_port_unreachable(socket: &impl AsRawSocket) -> io::Result<()> {
    report_port_unreachable(socket, false)
}

/// Whether an ICMP port-unreachable answering a send of `socket` is
/// reported, as WSAECONNRESET, on a later read. On a send none was when
/// tried, on one Windows 11 machine; the documentation allows it. Holds for
/// this socket and its clones, and for no other.
fn report_port_unreachable(socket: &impl AsRawSocket, on: bool) -> io::Result<()> {
    let on = u32::from(on);
    let mut returned = 0u32;
    // SAFETY: the socket is open for as long as it is borrowed; the input
    // buffer is `on`, a BOOL-sized value that outlives the call, and no
    // output buffer is given; the call is synchronous (no OVERLAPPED).
    let result = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as SOCKET,
            SIO_UDP_CONNRESET,
            &on as *const u32 as *const core::ffi::c_void,
            core::mem::size_of_val(&on) as u32,
            core::ptr::null_mut(),
            0,
            &mut returned,
            core::ptr::null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR {
        // SAFETY: no arguments; reads this thread's last socket error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

/// Whether a read of `socket` would not wait: a datagram is queued, or an
/// error for the next read (`WSAPoll`, with no wait). False if the call
/// fails.
///
/// Not `ioctlsocket(FIONREAD)`, which this asked before: on a real Windows
/// 11 machine it said 0 for as long as it was asked, 2 s and more, of 1 to 3
/// sockets in a hundred that had five datagrams queued, which a read then
/// gave.
fn queued(socket: &UdpSocket) -> bool {
    polled(socket) & (POLLRDNORM | POLLERR) != 0
}

/// What `WSAPoll` says of `socket` now; 0 for nothing, or if the call fails.
fn polled(socket: &UdpSocket) -> i16 {
    let mut look = WSAPOLLFD {
        fd: socket.as_raw_socket() as SOCKET,
        events: POLLRDNORM,
        revents: 0,
    };
    // SAFETY: the socket is open for as long as `socket` is borrowed; one
    // entry is given, which outlives the call.
    let ready = unsafe { WSAPoll(&mut look, 1, 0) };
    if ready > 0 {
        look.revents
    } else {
        0
    }
}

/// No read of [`refused`] takes longer. None is made that could wait: this
/// is for what the documentation does not foresee, as a thread that waits
/// there for ever would hold up the end of the stream.
const READ_MOST: Duration = Duration::from_millis(1);

/// A second handle on `sender`, a socket that only sends, on which
/// [`refused`] finds the ports that refused what it sent.
pub(crate) fn hear_refusals(sender: &UdpSocket) -> io::Result<UdpSocket> {
    let beside = sender.try_clone()?;
    // Of reads only, and no other handle reads.
    beside.set_read_timeout(Some(READ_MOST))?;
    report_port_unreachable(&beside, true)?;
    Ok(beside)
}

/// Whether a port refused what was sent, since the last look. Reads what
/// is queued, `limit` at most, and never waits, whatever the socket's
/// blocking mode. For one from [`hear_refusals`], and one thread.
pub(crate) fn refused(socket: &UdpSocket, limit: usize) -> bool {
    let mut refused = false;
    for _ in 0..limit {
        // Only this flag promises that a read does not wait; an error alone
        // does not. A refusal sets it.
        if polled(socket) & POLLRDNORM == 0 {
            break;
        }
        match socket.recv_from(&mut [0u8; 16]) {
            Err(error) if crate::net::is_timeout(&error) => break,
            Err(error) => {
                refused |= datagram_error(&error) == Some(DatagramError::PortUnreachable);
            }
            Ok(_) => {}
        }
    }
    refused
}

/// Discards what is queued on `socket` without waiting, up to `limit`
/// datagrams; gives how many. Meant for the one thread that reads the
/// socket: another reading it meanwhile could take a datagram between the
/// look and the read, and that read would then wait for the next.
pub(crate) fn drain_queued(socket: &UdpSocket, limit: u64) -> u64 {
    let mut buf = [0u8; 1500];
    let mut discarded = 0;
    let mut tries = 0;
    while tries < limit && queued(socket) {
        tries += 1;
        match socket.recv_from(&mut buf) {
            Ok(_) => discarded += 1,
            // WSAEMSGSIZE: a datagram longer than the buffer, discarded
            // all the same.
            Err(error) if datagram_error(&error) == Some(DatagramError::TooLong) => discarded += 1,
            // Not a datagram taken (an ICMP report, as WSAECONNRESET):
            // counted against the limit only, so this cannot spin.
            Err(_) => {}
        }
    }
    discarded
}

/// Sets the DF bit on `socket`'s datagrams and has Windows size them by the
/// interface alone (`IP_MTU_DISCOVER`, `IP_PMTUDISC_PROBE`).
pub(crate) fn never_fragment(socket: &UdpSocket) -> io::Result<()> {
    let value: i32 = IP_PMTUDISC_PROBE;
    // SAFETY: a valid socket and an int of the length given.
    let set = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_MTU_DISCOVER,
            (&raw const value).cast(),
            std::mem::size_of::<i32>() as i32,
        )
    };
    if set != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A loopback socket that reads with a short wait.
    fn reader() -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        socket
    }

    /// A loopback address and port that nothing holds, nor is given.
    fn closed_port() -> std::net::SocketAddr {
        let port = crate::keepalive::tests::two_ports();
        (std::net::Ipv4Addr::LOCALHOST, port).into()
    }

    #[test]
    fn a_datagram_longer_than_the_buffer_is_its_own_error_and_the_next_is_read() {
        let socket = reader();
        let to = socket.local_addr().unwrap();
        socket.send_to(&[1u8; 2000], to).unwrap();
        socket.send_to(b"next", to).unwrap();
        let mut buf = [0u8; 1500];
        let error = socket.recv_from(&mut buf).unwrap_err();
        assert_eq!(
            datagram_error(&error),
            Some(DatagramError::TooLong),
            "{error:?}"
        );
        let (length, _) = socket.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..length], b"next");
    }

    /// Measured, not assumed: with `SIO_UDP_CONNRESET` on (Windows'
    /// default), a send to a closed port on loopback makes the next read
    /// fail with WSAECONNRESET; with it off, the read only waits.
    #[test]
    fn a_closed_port_answers_a_later_read_unless_told_not_to() {
        let mut buf = [0u8; 16];
        let reporting = reader();
        reporting.send_to(b"to nobody", closed_port()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let error = reporting.recv_from(&mut buf).unwrap_err();
        assert_eq!(
            datagram_error(&error),
            Some(DatagramError::PortUnreachable),
            "{error:?}"
        );

        let quiet = reader();
        ignore_port_unreachable(&quiet).unwrap();
        quiet.send_to(b"to nobody", closed_port()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let error = quiet.recv_from(&mut buf).unwrap_err();
        assert_eq!(datagram_error(&error), None, "{error:?}");
        assert!(crate::net::is_timeout(&error), "{error:?}");
    }

    /// ST 2110-10 6.3: Windows takes the setting, and a datagram larger than
    /// the largest there is is refused.
    #[test]
    fn a_socket_can_be_told_never_to_fragment() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        never_fragment(&socket).unwrap();
        let (mut value, mut length) = (0i32, std::mem::size_of::<i32>() as i32);
        // SAFETY: a valid socket, an int and its length.
        let got = unsafe {
            windows_sys::Win32::Networking::WinSock::getsockopt(
                socket.as_raw_socket() as usize,
                IPPROTO_IP,
                IP_MTU_DISCOVER,
                (&raw mut value).cast(),
                &mut length,
            )
        };
        assert_eq!((got, value), (0, IP_PMTUDISC_PROBE));
        socket
            .send_to(b"whole", socket.local_addr().unwrap())
            .unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(socket.recv(&mut buf).unwrap(), 5);
    }

    #[test]
    fn the_library_opens_its_sockets_with_port_unreachable_off() {
        let mut buf = [0u8; 16];
        let receiver = crate::net::open_receiver(
            std::net::Ipv4Addr::LOCALHOST,
            0,
            std::net::Ipv4Addr::LOCALHOST,
            false,
        )
        .unwrap();
        receiver.send_to(b"to nobody", closed_port()).unwrap();
        let sender = crate::net::open_sender(std::net::Ipv4Addr::LOCALHOST, 1, 0).unwrap();
        sender.send_to(b"to nobody", closed_port()).unwrap();
        sender
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        for socket in [&receiver, &sender] {
            let error = socket.recv_from(&mut buf).unwrap_err();
            assert!(crate::net::is_timeout(&error), "{error:?}");
        }
    }

    /// The one socket asked for them is told of refusals, its sends go on,
    /// and no other socket of the program hears of any.
    #[test]
    fn refusals_are_heard_on_the_socket_that_asked_and_on_no_other() {
        let here = std::net::Ipv4Addr::LOCALHOST;
        let sender = crate::net::open_sender(here, 1, 0).unwrap();
        let other = crate::net::open_sender(here, 1, 0).unwrap();
        let receiver = crate::net::open_receiver(here, 0, here, false).unwrap();
        let heard = hear_refusals(&sender).unwrap();
        let closed = closed_port();
        // Nothing there: a read made all the same ends by itself.
        let began = std::time::Instant::now();
        let nothing = heard.recv_from(&mut [0; 16]).unwrap_err();
        assert!(crate::net::is_timeout(&nothing), "{nothing}");
        assert!(began.elapsed() < Duration::from_secs(2));
        assert!(!refused(&heard, 10));
        // A refusal shows as something to read, not as an error alone. (One
        // packet, before the many: Windows refuses only so many a second.)
        assert_eq!(sender.send_to(b"one", closed).unwrap(), 3);
        std::thread::sleep(Duration::from_millis(50));
        assert_ne!(polled(&heard) & POLLRDNORM, 0);
        assert!(refused(&heard, 10));
        for _ in 0..500 {
            assert_eq!(sender.send_to(b"to nobody", closed).unwrap(), 9);
        }
        for socket in [&other, &receiver] {
            socket.send_to(b"to nobody", closed).unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(refused(&heard, 4096));
        assert!(!refused(&heard, 4096), "read once");
        for socket in [&other, &receiver] {
            assert!(!queued(socket));
        }
        // What somebody sends to its port, short or long, is no refusal.
        let to = sender.local_addr().unwrap();
        other.send_to(b"hello", to).unwrap();
        other.send_to(&[0; 1000], to).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(queued(&heard));
        assert!(!refused(&heard, 10) && !queued(&heard));
    }

    /// On loopback a receiver is bound to 127.0.0.1, not 0.0.0.0, so that
    /// nothing from another machine reaches it, and it still hears a
    /// group sent to on loopback.
    #[test]
    fn a_receiver_on_loopback_is_bound_to_loopback_and_hears_its_group() {
        use std::net::{Ipv4Addr, SocketAddr};
        let group = Ipv4Addr::new(239, 69, 250, 90);
        let receiver = crate::net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).unwrap();
        let bound = receiver.local_addr().unwrap();
        assert_eq!(bound.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
        let sender = crate::net::open_sender(Ipv4Addr::LOCALHOST, 0, 0).unwrap();
        sender.send_to(b"heard", (group, bound.port())).unwrap();
        let mut buf = [0u8; 16];
        let (length, from) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..length], b"heard");
        assert!(matches!(from, SocketAddr::V4(from) if from.ip().is_loopback()));
    }

    #[test]
    fn what_is_queued_is_discarded_and_then_nothing_waits() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = socket.local_addr().unwrap();
        assert!(!queued(&socket));
        assert_eq!(drain_queued(&socket, 256), 0, "nothing queued");
        for _ in 0..5 {
            socket.send_to(b"stale", to).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(queued(&socket));
        assert_eq!(drain_queued(&socket, 3), 3, "held to the limit");
        assert_eq!(drain_queued(&socket, 256), 2);
        assert!(!queued(&socket));
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        assert!(
            socket.recv_from(&mut [0; 16]).is_err(),
            "drained to the last"
        );
    }
}
