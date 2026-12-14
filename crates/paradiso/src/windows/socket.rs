// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Reading what is queued on a socket without waiting, on Windows, which
//! has no `MSG_DONTWAIT`: `ioctlsocket(FIONREAD)` says how many bytes are
//! pending, and a read made only while some are cannot wait. The socket's
//! blocking mode, shared with every thread that uses it, is left alone.
//!
//! UNTESTED ON A REAL MACHINE: built, linted and unit-tested on CI's
//! Windows runner only.

use std::net::UdpSocket;
use std::os::windows::io::AsRawSocket;

use windows_sys::Win32::Networking::WinSock::{ioctlsocket, FIONREAD, SOCKET};

/// Whether a datagram is queued on `socket` (FIONREAD above 0). An empty
/// datagram is not seen, nor is anything if the call fails.
fn queued(socket: &UdpSocket) -> bool {
    let mut pending = 0u32;
    // SAFETY: the socket is open for as long as `socket` is borrowed;
    // FIONREAD only writes the u32 given.
    let result = unsafe { ioctlsocket(socket.as_raw_socket() as SOCKET, FIONREAD, &mut pending) };
    result == 0 && pending > 0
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
            Err(error) if error.raw_os_error() == Some(10040) => discarded += 1,
            // Not a datagram taken (an ICMP report, as WSAECONNRESET):
            // counted against the limit only, so this cannot spin.
            Err(_) => {}
        }
    }
    discarded
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
