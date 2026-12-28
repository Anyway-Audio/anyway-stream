// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Who asks on the local socket, and who does not take his answers.
//!
//! An answer lies in the asker's queue until it is taken, on the account of
//! the socket that sent it, which holds only so much. So somebody who asks
//! from many sockets and reads none would use up the room for everybody, and
//! PipeWire waits for its answer for ever. Here each asker, and each user, has
//! a share of the room and no more ([`Ledger`]). What lies unread is counted
//! as sent, and the system is asked what was taken only when a share seems to
//! be used up ([`queues`]).

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

/// Unread answers that one asker may have: he waits for one at a time.
pub(super) const EACH: u32 = 16;
/// The part of the room that all askers of one user may fill.
const USERS_SHARE: usize = 8;

/// A socket's name as the system gives it: a path, or, after a zero, a name of
/// its own kind that is no file.
pub(super) type Name = Vec<u8>;

/// Whether there is a socket of that name, and whether something lies unread
/// in it.
pub(super) type Queues = HashMap<Name, bool>;

/// What an answer of `length` octets takes of the room, at least: the system
/// counts what it sets aside for it, not what it holds.
pub(super) fn cost(length: usize) -> usize {
    768 + 512 * length.saturating_sub(180).div_ceil(512)
}

/// The answers that may lie unread, by user and asker.
#[derive(Debug)]
pub(super) struct Ledger {
    room: usize,
    unread: HashMap<u32, Unread>,
}

/// Those of one user.
#[derive(Debug, Default)]
struct Unread {
    /// What they take together.
    takes: usize,
    /// How many each asker has, and what they take.
    by: HashMap<Name, (u32, usize)>,
}

impl Ledger {
    pub(super) fn new(room: usize) -> Ledger {
        Ledger {
            room,
            unread: HashMap::new(),
        }
    }

    /// Whether `user`'s asker `name` may have one more answer now.
    pub(super) fn has_room(&self, user: u32, name: &Name) -> bool {
        let Some(all) = self.unread.get(&user) else {
            return true;
        };
        let his = all.by.get(name).map_or(0, |(count, _)| *count);
        his < EACH && all.takes < self.room / USERS_SHARE
    }

    /// An answer that takes `takes` of the room was sent to him.
    pub(super) fn sent(&mut self, user: u32, name: Name, takes: usize) {
        let all = self.unread.entry(user).or_default();
        let (count, sum) = all.by.entry(name).or_default();
        *count += 1;
        *sum += takes;
        all.takes += takes;
    }

    /// Nothing lies unread anywhere.
    pub(super) fn all_taken(&mut self) {
        self.unread.clear();
    }

    /// Forgets those who have taken all, by what the system says of the
    /// sockets now. One that is not among them has gone with what lay in it;
    /// but a path may be that of a socket in another network namespace, which
    /// is not seen from here, and stays.
    pub(super) fn look(&mut self, queues: &Queues) {
        let stays = |name: &Name| match queues.get(name) {
            Some(unread) => *unread,
            None => name.first().is_some_and(|first| *first != 0),
        };
        for all in self.unread.values_mut() {
            all.by.retain(|name, _| stays(name));
            all.takes = all.by.values().map(|(_, takes)| takes).sum();
        }
        self.unread.retain(|_, all| !all.by.is_empty());
    }
}

/// Every numbers' range in `/etc/subuid` belongs to one user, who can start
/// programs under all of them: they share what one user has.
#[derive(Debug, Default)]
pub(super) struct Lent(Vec<(u32, u32)>);

impl Lent {
    pub(super) fn here() -> Lent {
        let text = super::careful::settings("/etc/subuid".as_ref(), "").unwrap_or_default();
        Lent::read(&String::from_utf8_lossy(&text))
    }

    fn read(text: &str) -> Lent {
        let range = |line: &str| {
            let mut words = line.trim().split(':').skip(1);
            let first: u32 = words.next()?.parse().ok()?;
            let count: u32 = words.next()?.parse().ok()?;
            Some((first, first.checked_add(count.checked_sub(1)?)?))
        };
        Lent(text.lines().filter_map(range).collect())
    }

    /// Whom `user` counts as.
    pub(super) fn whose(&self, user: u32) -> u32 {
        let within = |(first, last): &&(u32, u32)| (*first..=*last).contains(&user);
        self.0.iter().find(within).map_or(user, |(first, _)| *first)
    }
}

/// Every named UNIX socket in this network namespace (sock_diag(7)). Any user
/// may ask that.
pub(super) fn queues() -> io::Result<Queues> {
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const SHOW_NAME: u32 = 0x01;
    const SHOW_QUEUE: u32 = 0x10;
    // SAFETY: gives a new descriptor or -1.
    let socket = unsafe {
        let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC;
        libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_SOCK_DIAG)
    };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor that nobody else has.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    // The kernel answers at once. Should it not, nobody waits here.
    let limit = libc::timeval {
        tv_sec: 1,
        tv_usec: 0,
    };
    // SAFETY: the option takes one timeval, whose size is given.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const limit).cast(),
            std::mem::size_of_val(&limit) as libc::socklen_t,
        );
    }
    let mut ask = Vec::with_capacity(40);
    ask.extend(40_u32.to_ne_bytes());
    ask.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    ask.extend(((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    ask.extend([0; 8]);
    ask.extend([libc::AF_UNIX as u8, 0, 0, 0]);
    // In every state, whatever number.
    ask.extend(u32::MAX.to_ne_bytes());
    ask.extend([0; 4]);
    ask.extend((SHOW_NAME | SHOW_QUEUE).to_ne_bytes());
    ask.extend([0; 8]);
    // SAFETY: the buffer and its length; the kernel is whom an unconnected one
    // sends to.
    let sent = unsafe { libc::send(socket.as_raw_fd(), ask.as_ptr().cast(), ask.len(), 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = Queues::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        // SAFETY: the buffer and its length.
        let n = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_TRUNC,
            )
        };
        let n = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
        if n > buf.len() {
            return Err(io::Error::other("too long an answer"));
        }
        if read_queues(&buf[..n], &mut found)? {
            return Ok(found);
        }
    }
}

fn number<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at + N)?.try_into().ok()
}

/// Reads one datagram of [`queues`]' answer; whether it was the last.
fn read_queues(mut bytes: &[u8], found: &mut Queues) -> io::Result<bool> {
    const NAME: u16 = 0;
    const QUEUE: u16 = 4;
    let whole = |length: usize| length.next_multiple_of(4);
    while let (Some(length), Some(kind)) = (number(bytes, 0), number(bytes, 4)) {
        let length = u32::from_ne_bytes(length) as usize;
        let kind = libc::c_int::from(u16::from_ne_bytes(kind));
        if kind == libc::NLMSG_DONE {
            return Ok(true);
        }
        let Some(message) = bytes.get(16..length) else {
            return Err(io::Error::other("an answer that cannot be read"));
        };
        if kind == libc::NLMSG_ERROR {
            let error = number(message, 0).map_or(0, i32::from_ne_bytes);
            return Err(io::Error::from_raw_os_error(-error));
        }
        let (mut name, mut unread) = (None, false);
        let mut rest = message.get(16..).unwrap_or(&[]);
        while let (Some(length), Some(kind)) = (number(rest, 0), number(rest, 2)) {
            let length = usize::from(u16::from_ne_bytes(length));
            let Some(value) = rest.get(4..length) else {
                break;
            };
            match u16::from_ne_bytes(kind) {
                NAME => name = Some(value.to_vec()),
                QUEUE => {
                    unread = number(value, 0).is_some_and(|n| u32::from_ne_bytes(n) > 0);
                }
                _ => {}
            }
            rest = rest.get(whole(length)..).unwrap_or(&[]);
        }
        if let Some(name) = name {
            // Two may have had the same path, one after the other.
            *found.entry(name).or_default() |= unread;
        }
        bytes = bytes.get(whole(length)..).unwrap_or(&[]);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    #[test]
    fn a_user_who_takes_nothing_uses_up_his_own_share_and_no_other() {
        let mut ledger = Ledger::new(80_000);
        let name = |n: usize| format!("\0{n}").into_bytes();
        // One asker has his own limit.
        for _ in 0..EACH {
            assert!(ledger.has_room(1000, &name(0)));
            ledger.sent(1000, name(0), 100);
        }
        assert!(!ledger.has_room(1000, &name(0)));
        assert!(ledger.has_room(1000, &name(1)));
        // And all of one user's together.
        let sent = (1..100).take_while(|n| {
            let room = ledger.has_room(1000, &name(*n));
            ledger.sent(1000, name(*n), 1_000);
            room
        });
        assert_eq!(sent.count(), 9);
        assert!(!ledger.has_room(1000, &name(500)));
        assert!(ledger.has_room(1001, &name(501)));
        // The system says what was taken: 1 and 3 on; 2 has gone.
        let queues: Queues = [(name(0), true), (name(1), false), (b"/a".to_vec(), false)].into();
        ledger.sent(1001, b"/a".to_vec(), 1);
        ledger.sent(1001, b"/b".to_vec(), 1);
        ledger.look(&queues);
        assert!(!ledger.has_room(1000, &name(0)));
        assert!(ledger.has_room(1000, &name(1)));
        // A path that is not seen may lie in another network namespace.
        assert_eq!(ledger.unread[&1001].by.len(), 1);
        assert_eq!(ledger.unread[&1001].by[b"/b".as_slice()], (1, 1));
        assert_eq!(ledger.unread[&1001].takes, 1);
        ledger.all_taken();
        assert!(ledger.has_room(1000, &name(0)));
    }

    #[test]
    fn numbers_lent_to_one_user_count_as_one() {
        let lent = Lent::read("bob:100000:65536\n\nx:y\nann:165536:65536\nbad:4294967295:9\n");
        assert_eq!(lent.whose(1000), 1000);
        assert_eq!([100_000, 165_535].map(|u| lent.whose(u)), [100_000; 2]);
        assert_eq!(lent.whose(165_536), 165_536);
        assert_eq!(lent.whose(300_000), 300_000);
    }

    #[test]
    fn the_system_says_who_has_not_read() {
        let named = |name: &str| {
            let name = format!("anyway-queue-{name}-{}", std::process::id());
            let address = SocketAddr::from_abstract_name(&name).unwrap();
            let socket = UnixDatagram::bind_addr(&address).unwrap();
            (socket, address, format!("\0{name}").into_bytes())
        };
        let (reads, to_reads, reads_name) = named("reads");
        let (lazy, to_lazy, lazy_name) = named("lazy");
        for to in [&to_reads, &to_lazy] {
            lazy.send_to_addr(b"answer", to).unwrap();
        }
        reads.recv(&mut [0; 9]).unwrap();
        let queues = queues().unwrap();
        assert_eq!(queues.get(&reads_name), Some(&false));
        assert_eq!(queues.get(&lazy_name), Some(&true));
        assert_eq!(queues.get(b"\0nobody".as_slice()), None);
    }

    #[test]
    fn what_cannot_be_read_ends() {
        let mut found = Queues::new();
        assert!(!read_queues(&[], &mut found).unwrap());
        assert!(read_queues(&[0; 16], &mut found).is_err());
        let mut long = [0_u8; 40];
        long[0] = 200;
        assert!(read_queues(&long, &mut found).is_err());
        let done = [16, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(cfg!(target_endian = "big") || read_queues(&done, &mut found).unwrap());
        assert!(found.is_empty());
    }
}
