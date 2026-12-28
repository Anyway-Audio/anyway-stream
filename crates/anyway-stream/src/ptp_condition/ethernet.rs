// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A look for PTP that this library cannot follow, or that goes past its
//! sockets: PTP straight over Ethernet and gPTP (EtherType 0x88F7), and
//! peer delay messages on the peer delay group. Both only listen, on sockets
//! of their own; the clock's are not touched.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};

use crate::foot::Foot;
use crate::proto::ptp::{self, ClockIdentity};

/// Whether PTP straight over Ethernet was looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EthernetLook {
    /// Not looked: there was no need to, or this system has no way to.
    #[default]
    NotLooked,
    /// The system does not let this program look (Linux: CAP_NET_RAW).
    NotPermitted,
    /// Looked for.
    Looked,
}

/// What was heard straight over Ethernet since the look was opened. Most
/// switches do not pass gPTP on, so of that only the device at the other end
/// of the cable is heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EthernetHeard {
    /// PTP (majorSdoId 0): when, local time.
    pub ptp_ns: Option<i64>,
    /// gPTP (IEEE 802.1AS, majorSdoId 1): when, local time.
    pub gptp_ns: Option<i64>,
}

/// Listens for PTP straight over Ethernet on one interface.
#[derive(Debug)]
pub struct EthernetListener {
    #[cfg(target_os = "linux")]
    socket: std::os::fd::OwnedFd,
    heard: EthernetHeard,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const ETHERTYPE_PTP: u16 = 0x88f7;
    /// The addresses PTP uses over Ethernet (IEEE 1588-2019 Annex E): all
    /// but the peer delay messages, and those, which gPTP uses for all.
    const GROUPS: [[u8; 6]; 2] = [
        [0x01, 0x1b, 0x19, 0x00, 0x00, 0x00],
        [0x01, 0x80, 0xc2, 0x00, 0x00, 0x0e],
    ];
    /// Frames read in one look, at most.
    const AT_ONCE: usize = 256;

    impl EthernetListener {
        /// Opens it on the interface that holds `interface`. Fails with
        /// [`io::ErrorKind::PermissionDenied`] without CAP_NET_RAW.
        pub fn open(interface: Ipv4Addr) -> io::Result<EthernetListener> {
            let index = Foot::at(interface)?.index;
            let kind = libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
            // Protocol 0: nothing is queued before it is bound to one interface.
            // SAFETY: a plain system call; the descriptor is owned at once.
            let socket = unsafe {
                let fd = libc::socket(libc::AF_PACKET, kind, 0);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                OwnedFd::from_raw_fd(fd)
            };
            // SAFETY: all-zero is a valid sockaddr_ll; its size is given.
            let bound = unsafe {
                let mut address: libc::sockaddr_ll = std::mem::zeroed();
                address.sll_family = libc::AF_PACKET as u16;
                address.sll_protocol = ETHERTYPE_PTP.to_be();
                address.sll_ifindex = index as i32;
                libc::bind(
                    socket.as_raw_fd(),
                    std::ptr::from_ref(&address).cast(),
                    size_of_val(&address) as libc::socklen_t,
                )
            };
            if bound != 0 {
                return Err(io::Error::last_os_error());
            }
            for group in GROUPS {
                // SAFETY: as above, with a packet_mreq.
                let joined = unsafe {
                    let mut join: libc::packet_mreq = std::mem::zeroed();
                    join.mr_ifindex = index as i32;
                    join.mr_type = libc::PACKET_MR_MULTICAST as u16;
                    join.mr_alen = 6;
                    join.mr_address[..6].copy_from_slice(&group);
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::SOL_PACKET,
                        libc::PACKET_ADD_MEMBERSHIP,
                        std::ptr::from_ref(&join).cast(),
                        size_of_val(&join) as libc::socklen_t,
                    )
                };
                if joined != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(EthernetListener {
                socket,
                heard: EthernetHeard::default(),
            })
        }

        /// What was heard so far; `now_ns` is the local time. Never waits.
        pub fn look(&mut self, now_ns: i64) -> EthernetHeard {
            let mut frame = [0u8; 64];
            for _ in 0..AT_ONCE {
                // SAFETY: the buffer, the address and their sizes are this
                // function's own.
                let (length, kind) = unsafe {
                    let mut from: libc::sockaddr_ll = std::mem::zeroed();
                    let mut size = size_of_val(&from) as libc::socklen_t;
                    let length = libc::recvfrom(
                        self.socket.as_raw_fd(),
                        frame.as_mut_ptr().cast(),
                        frame.len(),
                        0,
                        std::ptr::from_mut(&mut from).cast(),
                        &mut size,
                    );
                    (length, from.sll_pkttype)
                };
                if length < 0 {
                    break;
                }
                // Not what this computer sends, and a whole PTP header.
                if kind == libc::PACKET_OUTGOING || length < 34 || frame[1] & 0x0f != 2 {
                    continue;
                }
                match frame[0] >> 4 {
                    0 => self.heard.ptp_ns = Some(now_ns),
                    1 => self.heard.gptp_ns = Some(now_ns),
                    _ => {}
                }
            }
            self.heard
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl EthernetListener {
    /// Linux only so far: fails with [`io::ErrorKind::Unsupported`].
    pub fn open(_interface: Ipv4Addr) -> io::Result<EthernetListener> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Nothing.
    pub fn look(&mut self, _now_ns: i64) -> EthernetHeard {
        self.heard
    }
}

/// Whose peer delay messages were heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum PeersHeard {
    /// Nobody's in this clock's domain, nor the leader's.
    #[default]
    None,
    /// Those of another device in this clock's domain: a hint, no more.
    Neighbour,
    /// The leader's own.
    Leader,
}

/// Listens for peer delay messages on their group, for a clock that asks its
/// leader and gets no answer.
#[derive(Debug)]
pub(super) struct PeerListener {
    socket: UdpSocket,
    domain: u8,
    leader: ClockIdentity,
    heard: PeersHeard,
}

impl PeerListener {
    /// Fails elsewhere than on Linux ([`Foot::open`]).
    pub(super) fn open(
        interface: Ipv4Addr,
        domain: u8,
        leader: ClockIdentity,
    ) -> io::Result<PeerListener> {
        let socket = Foot::at(interface)?.open(ptp::PDELAY_MULTICAST, ptp::EVENT_PORT)?;
        socket.set_nonblocking(true)?;
        Ok(PeerListener {
            socket,
            domain,
            leader,
            heard: PeersHeard::None,
        })
    }

    /// Whether it listens for this leader's.
    pub(super) fn is_for(&self, leader: ClockIdentity) -> bool {
        self.leader == leader
    }

    /// Whose were heard since it was opened. Never waits.
    pub(super) fn heard(&mut self) -> PeersHeard {
        let mut message = [0u8; 256];
        for _ in 0..64 {
            let Ok(length) = self.socket.recv(&mut message) else {
                break;
            };
            self.heard = self
                .heard
                .max(whose(&message[..length], self.domain, self.leader));
        }
        self.heard
    }
}

/// Whose `message` is, if it is one of the peer delay mechanism.
fn whose(message: &[u8], domain: u8, leader: ClockIdentity) -> PeersHeard {
    let peers = message.len() >= 34
        && message[1] & 0x0f == 2
        && [ptp::PDELAY_REQ, ptp::PDELAY_RESP].contains(&(message[0] & 0x0f));
    if !peers {
        PeersHeard::None
    } else if message[20..28] == leader.0 {
        PeersHeard::Leader
    } else if message[4] == domain {
        PeersHeard::Neighbour
    } else {
        PeersHeard::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_strangers_peer_delay_is_not_taken_for_the_leaders() {
        let leader = ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, 1]);
        let message = |kind: u8, domain: u8, last: u8| {
            let mut bytes = [0u8; 54];
            (bytes[0], bytes[1], bytes[4]) = (kind, 2, domain);
            bytes[20..28].copy_from_slice(&leader.0);
            bytes[27] = last;
            whose(&bytes, 110, leader)
        };
        assert_eq!(message(ptp::PDELAY_REQ, 111, 7), PeersHeard::None);
        assert_eq!(message(ptp::PDELAY_REQ, 110, 7), PeersHeard::Neighbour);
        assert_eq!(message(ptp::PDELAY_REQ, 110, 1), PeersHeard::Leader);
        assert_eq!(message(ptp::DELAY_REQ, 110, 1), PeersHeard::None);
        assert_eq!(whose(&[2; 20], 110, leader), PeersHeard::None);
    }
}
