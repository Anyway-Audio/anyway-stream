// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the network says of packets too large for a later link: the ICMP
//! message of type 3, code 4, at which a sender should stop the stream
//! (AES67-2023 clause 6.1.2).
//!
//! Anyone can send such a message, and one that is believed ends the
//! stream. Linux believes one that names an open socket's addresses and
//! ports, which are no secret. So the system is told not to act on them
//! (`IP_PMTUDISC_PROBE`: packets go whole, whatever it was told of the
//! path) but to hand them over (`IP_RECVERR`), and one counts only when it
//! quotes a packet this stream sent lately, by its RTP header
//! ([`quotes_ours`]): the SSRC, and a sequence number and timestamp that
//! go together. A router that quotes only the 8 bytes RFC 792 asks for, so
//! nothing of that header, is not believed: its link drops the packets all
//! the same.
//!
//! Linux only. Elsewhere nothing is asked of the system, and nothing told.

use std::io;
use std::net::{SocketAddrV4, UdpSocket};

/// A message at most this old counts: how long ago a quoted packet may have
/// been sent.
const RECENT_NS: i64 = 2_000_000_000;
/// Messages read before one packet is sent, at most: a flood of them holds
/// the sending thread up no longer than this many reads take.
const READ_AT_ONCE: usize = 32;
/// The RTP header up to and with the SSRC.
const HEADER: usize = 12;
/// The IP and UDP headers of a packet sent.
const BELOW_RTP: usize = 28;

/// Whether `quoted`, the start of a datagram as an ICMP message quotes it
/// (from its UDP payload on), is one this stream sent in the last
/// [`RECENT_NS`]: `last` is the last packet sent, and packets are `frames`
/// frames and `packet_ns` long.
fn quotes_ours(quoted: &[u8], last: &[u8], frames: u32, packet_ns: i64) -> bool {
    let (Some(quoted), Some(last)) = (quoted.first_chunk::<HEADER>(), last.first_chunk::<HEADER>())
    else {
        return false;
    };
    let sequence = |h: &[u8; HEADER]| u16::from_be_bytes([h[2], h[3]]);
    let timestamp = |h: &[u8; HEADER]| u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
    let back = sequence(last).wrapping_sub(sequence(quoted));
    quoted[..2] == last[..2]
        && quoted[8..] == last[8..]
        && i64::from(back) * packet_ns <= RECENT_NS
        && timestamp(last).wrapping_sub(timestamp(quoted)) == u32::from(back) * frames
}

/// Has the system send `socket`'s packets whole or not at all, and, for a
/// unicast stream, hand over what the network says of them.
pub(crate) fn watch(socket: &UdpSocket, unicast: bool) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd as _;
        let set = |option: libc::c_int, value: libc::c_int| {
            // SAFETY: a valid socket and an int of the length given.
            let set = unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IP,
                    option,
                    (&raw const value).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            (set == 0)
                .then_some(())
                .ok_or_else(io::Error::last_os_error)
        };
        set(libc::IP_MTU_DISCOVER, libc::IP_PMTUDISC_PROBE)?;
        if unicast {
            set(libc::IP_RECVERR, 1)?;
        }
    }
    let _ = (socket, unicast);
    Ok(())
}

/// Reads what the network said of the packets sent on `socket` to `to`, and
/// gives the size a link on the way takes, bytes (0 when it does not say),
/// if a message that counts says that a packet was too large. `last` is the
/// last packet sent. No allocation, and no wait.
pub(crate) fn too_large(
    socket: &UdpSocket,
    to: SocketAddrV4,
    last: &[u8],
    frames: u32,
    packet_ns: i64,
) -> Option<u32> {
    for _ in 0..READ_AT_ONCE {
        let mut quoted = [0u8; HEADER];
        let said = read(socket, &mut quoted)?;
        if let Said::TooLarge { of, takes, length } = said {
            if of == to
                && (takes as usize) < last.len() + BELOW_RTP
                && quotes_ours(&quoted[..length], last, frames, packet_ns)
            {
                return Some(takes);
            }
        }
    }
    // More are waiting, for the next packet; the error the first of them set
    // on the socket would fail this one's send (reading it clears it).
    let _ = socket.take_error();
    None
}

/// One message.
enum Said {
    /// A packet to `of` was too large for a link that takes `takes` bytes;
    /// `length` bytes of its UDP payload were quoted.
    TooLarge {
        of: SocketAddrV4,
        takes: u32,
        length: usize,
    },
    Other,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn read(_: &UdpSocket, _: &mut [u8; HEADER]) -> Option<Said> {
    None
}

/// The next message kept for `socket`; `None` with none.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read(socket: &UdpSocket, quoted: &mut [u8; HEADER]) -> Option<Said> {
    use std::net::Ipv4Addr;
    use std::os::fd::AsRawFd as _;

    // Aligned for a `cmsghdr`, and room for the error and its address.
    let mut control = [0u64; 32];
    let mut parts = libc::iovec {
        iov_base: quoted.as_mut_ptr().cast(),
        iov_len: quoted.len(),
    };
    // SAFETY: for both, all zero is valid.
    let mut of: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_name = (&raw mut of).cast();
    message.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    message.msg_iov = &raw mut parts;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = std::mem::size_of_val(&control) as _;
    // SAFETY: every pointer in `message` is to a local that outlives the
    // call, with its length.
    let length = unsafe {
        libc::recvmsg(
            socket.as_raw_fd(),
            &raw mut message,
            libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
        )
    };
    let length = usize::try_from(length).ok()?;
    // SAFETY: the kernel wrote the control messages within `control`; the
    // error is read unaligned, and only from one long enough to hold it.
    #[allow(clippy::unnecessary_cast)] // another width with musl
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while let Some(h) = header.as_ref() {
            let whole = libc::CMSG_LEN(std::mem::size_of::<libc::sock_extended_err>() as _);
            if h.cmsg_level == libc::IPPROTO_IP
                && h.cmsg_type == libc::IP_RECVERR
                && h.cmsg_len as usize >= whole as usize
            {
                let error: libc::sock_extended_err =
                    std::ptr::read_unaligned(libc::CMSG_DATA(header).cast());
                if (error.ee_origin, error.ee_type, error.ee_code)
                    == (libc::SO_EE_ORIGIN_ICMP, 3, 4)
                {
                    let address = Ipv4Addr::from(u32::from_be(of.sin_addr.s_addr));
                    return Some(Said::TooLarge {
                        of: SocketAddrV4::new(address, u16::from_be(of.sin_port)),
                        takes: error.ee_info,
                        length: length.min(HEADER),
                    });
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    Some(Said::Other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(payload_type: u8, sequence: u16, timestamp: u32, ssrc: u32) -> Vec<u8> {
        let mut bytes = vec![0x80, payload_type];
        bytes.extend(sequence.to_be_bytes());
        bytes.extend(timestamp.to_be_bytes());
        bytes.extend(ssrc.to_be_bytes());
        bytes
    }

    /// Only a packet of this stream, sent lately, is one: everything a
    /// stranger could know (the addresses, the ports, the payload type, the
    /// time) is not enough.
    #[test]
    fn only_a_packet_this_stream_sent_lately_counts() {
        const SSRC: u32 = 0x1234_5678;
        // Over the wrap of both counters.
        let last = header(97, 5, 40, SSRC);
        let back = |n: u16| {
            let timestamp = 40u32.wrapping_sub(u32::from(n) * 6);
            header(97, 5u16.wrapping_sub(n), timestamp, SSRC)
        };
        let ours = |quoted: &[u8]| quotes_ours(quoted, &last, 6, 125_000);
        for n in [0, 1, 6, 16_000] {
            assert!(ours(&back(n)), "{n}");
        }
        assert!(!ours(&back(16_001)), "too long ago");
        assert!(!ours(&header(97, 6, 46, SSRC)), "not sent yet");
        assert!(!ours(&header(97, 5, 40, SSRC ^ 1)), "another stream");
        assert!(!ours(&header(96, 5, 40, SSRC)), "another payload");
        assert!(
            !ours(&header(97, 4, 40, SSRC)),
            "that number had another time"
        );
        assert!(!ours(&back(0)[..11]) && !ours(&[]), "too little is quoted");
    }
}
