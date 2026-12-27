// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The Syncs a clock sends to its clients by address: when each left, and
//! which clients seem gone.
//!
//! The kernel stamps a Sync as the driver takes it, which on a busy link is
//! some milliseconds after the send call. The thread that sends does not
//! wait for that: the stamp is read when it comes, by the thread that
//! listens on the same socket, and the Follow_Up goes then. Without a stamp
//! there is no Follow_Up, for the time of the call would be wrong by as long
//! as the Sync waited. Only where this driver has never stamped anything is
//! the middle of the call taken, at once, as for the clock's multicast Syncs.
//!
//! What is sent to an address that nobody answers for waits in the system
//! and never leaves, nor is it stamped. A client of which that is so
//! [`UNSTAMPED`] times in a row, [`LATE_NS`] each, is taken to be gone:
//! it is sent one now and then until one leaves. Otherwise what waits for
//! the dead would take the socket's room from the living.

use super::*;

/// A stamp has not come when it is this late.
const LATE_NS: i64 = 1_000_000_000;
/// It is waited for this long, as a sign of life.
const KEPT_NS: i64 = 10_000_000_000;
/// Times in a row that no stamp came after which a client is taken to be
/// gone. Syncs sent within half of [`LATE_NS`] count once: a queue that
/// drops some may drop a few in a row.
const UNSTAMPED: u32 = 3;
/// Syncs to one address that may wait for their stamp at a time: at 16 a
/// second they are a quarter of a second.
const MOST_WAITING: usize = 4;
/// How long a client that seems gone is sent none: twice as long each time,
/// from the first to the last of these.
const GONE_NS: (i64, i64) = (250_000_000, 2_000_000_000);

/// A Sync whose stamp has not been read.
struct Waiting {
    to: Ipv4Addr,
    sequence: u16,
    report: Sent,
    /// When its send call began and ended.
    call: (i64, i64),
    late: bool,
}

/// A client whose last Sync did not leave in time.
struct Unstamped {
    to: Ipv4Addr,
    in_a_row: u32,
    counted_ns: i64,
    /// None is sent until then, and for how long the last time.
    until_ns: i64,
    wait_ns: i64,
}

#[derive(Default)]
struct Book {
    waiting: Vec<Waiting>,
    unstamped: Vec<Unstamped>,
    /// This driver has stamped what these sockets sent.
    stamped: bool,
}

impl Book {
    /// What is late by now counts against its client.
    fn look(&mut self, now_ns: i64) {
        for sync in &mut self.waiting {
            if sync.late || now_ns - sync.call.1 < LATE_NS {
                continue;
            }
            sync.late = true;
            let known = self.unstamped.iter().position(|c| c.to == sync.to);
            let n = known.unwrap_or_else(|| {
                self.unstamped.push(Unstamped {
                    to: sync.to,
                    in_a_row: 0,
                    counted_ns: now_ns - LATE_NS,
                    until_ns: now_ns,
                    wait_ns: GONE_NS.0 / 2,
                });
                self.unstamped.len() - 1
            });
            let client = &mut self.unstamped[n];
            if now_ns - client.counted_ns < LATE_NS / 2 {
                continue;
            }
            client.counted_ns = now_ns;
            client.in_a_row += 1;
            if client.in_a_row >= UNSTAMPED {
                client.wait_ns = (client.wait_ns * 2).min(GONE_NS.1);
                client.until_ns = now_ns + client.wait_ns;
            }
        }
        self.waiting.retain(|sync| now_ns - sync.call.1 < KEPT_NS);
        // No client is served that long without being heard.
        self.unstamped
            .retain(|c| now_ns - c.until_ns < 600_000_000_000);
    }

    fn may_send(&mut self, to: Ipv4Addr, now_ns: i64) -> bool {
        self.look(now_ns);
        let waiting = self.waiting.iter().filter(|s| s.to == to && !s.late);
        let gone = self
            .unstamped
            .iter()
            .find(|c| c.to == to && c.in_a_row >= UNSTAMPED);
        match gone {
            Some(client) => now_ns >= client.until_ns && waiting.count() == 0,
            None => waiting.count() < MOST_WAITING,
        }
    }

    /// A Sync to `to` left: which one, if it is one to follow up.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn left(&mut self, to: Ipv4Addr, sequence: u16) -> Option<Waiting> {
        self.stamped = true;
        // One long late shows that the client is there all the same.
        self.unstamped.retain(|client| client.to != to);
        let n = self
            .waiting
            .iter()
            .position(|s| s.to == to && s.sequence == sequence)?;
        let sync = self.waiting.swap_remove(n);
        // What was sent to it before is not still in the queue: it was
        // dropped there, and says nothing of the client.
        self.waiting
            .retain(|other| other.to != to || other.call.0 > sync.call.0);
        Some(sync)
    }
}

/// See the module's documentation.
#[derive(Default)]
pub(super) struct ToClients {
    /// Whether the kernel was asked for stamps and took it.
    asked: AtomicBool,
    book: Mutex<Book>,
    /// For tests: as where the driver gives no stamp.
    unstamped_for_test: AtomicBool,
}

impl ToClients {
    /// Asks the kernel to stamp what `event` sends.
    pub(super) fn ask(&self, event: &UdpSocket) {
        // Stamps come with the packet, which some systems keep from programs
        // without privilege: taken as a driver that does not stamp.
        #[cfg(target_os = "linux")]
        self.asked.store(
            std::fs::read_to_string("/proc/sys/net/core/tstamp_allow_data")
                .map_or(true, |allowed| allowed.trim() != "0")
                && crate::timestamping::linux::enable_timestamping_with_packets(event).is_ok(),
            Ordering::Relaxed,
        );
        #[cfg(not(target_os = "linux"))]
        let _ = event;
    }

    /// The sockets are held to another interface, whose driver may be
    /// another.
    pub(super) fn forget(&self) {
        *recover(&self.book) = Book::default();
    }

    /// Sends one Sync with `send`, unless its client seems gone. Gives when
    /// it left where that is all that will ever be known; elsewhere its
    /// stamp comes later ([`ToClients::stamps`]). `stamps_here` is whether
    /// this interface's driver is known to stamp, from what else was sent on
    /// it.
    pub(super) fn send(
        &self,
        (to, sequence): (Ipv4Addr, u16),
        report: Sent,
        stamps_here: bool,
        send: impl FnOnce() -> io::Result<usize>,
    ) -> io::Result<Option<Departure>> {
        // Held over the call: its stamp may be read before it returns.
        let mut book = recover(&self.book);
        let before = local_now_ns();
        let stamps = self.asked.load(Ordering::Relaxed) && (stamps_here || book.stamped);
        if stamps && !book.may_send(to, before) {
            return Ok(None);
        }
        send()?;
        let after = local_now_ns();
        if self.asked.load(Ordering::Relaxed) {
            if !stamps {
                // Waited for as a sign that the driver does stamp.
                book.waiting.clear();
            }
            book.waiting.push(Waiting {
                to,
                sequence,
                report,
                call: (before, after),
                late: !stamps,
            });
        }
        Ok((!stamps).then_some(Departure::Between(before, after)))
    }

    /// The stamps that have come: for each Sync to follow up, its report and
    /// when it left; and whether there was any stamp.
    #[cfg(target_os = "linux")]
    fn stamps(&self, event: &UdpSocket) -> (Vec<(Sent, Departure)>, bool) {
        let (mut out, mut any) = (Vec::new(), false);
        // As many as all clients can have waiting, and a few.
        for _ in 0..512 {
            let Ok(Some(packet)) = crate::timestamping::linux::tx_packet(event, SYNC_OCTETS) else {
                break;
            };
            any = true;
            if self.unstamped_for_test.load(Ordering::Relaxed) {
                continue;
            }
            let Some(sync) = recover(&self.book).left(packet.to, packet.sequence) else {
                continue;
            };
            if sync.late {
                continue;
            }
            // Refused where the wall clock was stepped in between.
            if let Some(at) = crate::timestamping::departures::to_local(packet.wall_ns, sync.call.0)
            {
                out.push((sync.report, Departure::Kernel(at)));
            }
        }
        (out, any)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn withhold_stamps(&self) {
        self.unstamped_for_test.store(true, Ordering::Relaxed);
    }
}

/// Octets of a Sync (IEEE 1588-2019 Table 44).
#[cfg(target_os = "linux")]
const SYNC_OCTETS: usize = 44;

/// Waits up to 50 ms until something came in on `event`, reading the stamps
/// of what left it meanwhile: those, for their Follow_Ups, and whether there
/// is a message to read.
#[cfg(target_os = "linux")]
pub(super) fn wait(event: &UdpSocket, sent: &ToClients) -> (Vec<(Sent, Departure)>, bool) {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: event.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: polls one descriptor, which `event` keeps open.
    let ready = unsafe { libc::poll(&mut poll, 1, 50) };
    if ready <= 0 {
        return (Vec::new(), ready < 0);
    }
    let error = poll.revents & !libc::POLLIN != 0;
    let (stamps, any) = if error {
        sent.stamps(event)
    } else {
        (Vec::new(), false)
    };
    // An error of the socket's own is for the read to take.
    (stamps, poll.revents & libc::POLLIN != 0 || error && !any)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEAD: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
    const LIVE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
    const MS: i64 = 1_000_000;

    fn report(sequence: u16) -> Sent {
        Sent::UnicastSync {
            client: 1,
            sequence,
        }
    }

    fn send(book: &mut Book, to: Ipv4Addr, sequence: u16, now: i64) -> bool {
        let may = book.may_send(to, now);
        if may {
            book.waiting.push(Waiting {
                to,
                sequence,
                report: report(sequence),
                call: (now, now),
                late: false,
            });
        }
        may
    }

    /// 8 Syncs a second for a minute, to a client that is gone and to one
    /// behind a queue of `queue_ms`.
    fn minute(queue_ms: i64) -> (u32, u32, u32) {
        let mut book = Book::default();
        let (mut dead, mut live, mut followed_up) = (0, 0, 0);
        let mut queue = std::collections::VecDeque::new();
        for ms in 0..60_000i64 {
            let now = ms * MS;
            while queue.front().is_some_and(|&(at, _)| at <= now) {
                let (_, sequence) = queue.pop_front().unwrap();
                let sync = book.left(LIVE, sequence).expect("it was sent");
                assert_eq!(sync.report, report(sequence));
                followed_up += u32::from(!sync.late);
            }
            if ms % 125 == 0 {
                let n = (ms / 125) as u16;
                dead += u32::from(send(&mut book, DEAD, n, now));
                if send(&mut book, LIVE, n, now) {
                    live += 1;
                    queue.push_back((now + queue_ms * MS, n));
                }
                assert!(book.waiting.len() <= 2 * (KEPT_NS / GONE_NS.0) as usize);
            }
        }
        (dead, live, followed_up)
    }

    #[test]
    fn a_client_is_gone_after_several_syncs_that_never_left_and_not_before() {
        for queue_ms in [0, 2, 20, 400] {
            let (dead, live, followed_up) = minute(queue_ms);
            println!("queue {queue_ms} ms: {dead} to the dead, {live} to the live");
            assert!((20..=45).contains(&dead), "{dead}");
            assert_eq!(live, 480);
            assert!(followed_up >= 476, "{followed_up}");
        }
        // Behind over a second of queue: fewer, but it is not lost.
        let (_, live, _) = minute(1_500);
        println!("queue 1500 ms: {live} to the live");
        assert!(live > 60, "{live}");
    }

    /// A queue that drops one in four: the client is sent on all the same.
    /// Before: pauses of 6.5 s at one in five, 12.5 s at three in ten.
    #[test]
    fn syncs_that_a_queue_drops_do_not_stop_the_next() {
        let mut book = Book::default();
        let (mut sent, mut longest, mut last, mut seed) = (0, 0, 0, 7u32);
        for n in 0..4_800i64 {
            let now = n * 125 * MS;
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            if !send(&mut book, LIVE, n as u16, now) {
                continue;
            }
            sent += 1;
            if (seed >> 16) % 4 != 0 {
                longest = longest.max(now - last);
                last = now;
                assert!(book.left(LIVE, n as u16).is_some());
            }
        }
        println!("{sent} of 4800 sent, longest gap {} ms", longest / MS);
        assert!(sent > 4_700, "{sent}");
        assert!(longest <= 2_500 * MS, "{longest}");
    }

    /// What the review found on 2026-12-26: 512 sends took 560 ms while the
    /// stamps were withheld, and every client was taken for gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_driver_that_never_stamps_costs_no_wait_and_no_sync() {
        let to = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let from = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let there = to.local_addr().unwrap();
        for withheld in [true, false] {
            let sent = ToClients::default();
            sent.ask(&from);
            if withheld {
                sent.withhold_stamps();
            }
            let started = std::time::Instant::now();
            for n in 0..512u16 {
                let left = sent
                    .send((Ipv4Addr::LOCALHOST, n), report(n), false, || {
                        from.send_to(&[0; 44], there)
                    })
                    .unwrap();
                if withheld {
                    assert!(matches!(left, Some(Departure::Between(..))), "{n}");
                }
                sent.stamps(&from);
            }
            println!("withheld {withheld}: 512 sends in {:?}", started.elapsed());
            assert!(started.elapsed() < Duration::from_millis(200));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stamps_read_later_are_of_the_right_sync_and_none_is_guessed() {
        let to = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let from = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let there = to.local_addr().unwrap();
        let sent = ToClients::default();
        sent.ask(&from);
        let mut calls = Vec::new();
        for n in 0..4u16 {
            let mut bytes = [0u8; 44];
            bytes[30..32].copy_from_slice(&(700 + n).to_be_bytes());
            let before = local_now_ns();
            let left = sent
                .send((Ipv4Addr::LOCALHOST, 700 + n), report(n), true, || {
                    from.send_to(&bytes, there)
                })
                .unwrap();
            assert_eq!(left, None, "its stamp is waited for");
            calls.push((before, local_now_ns()));
            std::thread::sleep(Duration::from_millis(3));
        }
        // One that is not ours is passed over.
        from.send_to(&[0; 60], there).unwrap();
        let (stamps, readable) = wait(&from, &sent);
        assert!(!readable);
        assert_eq!(stamps.len(), 4);
        for (n, (sync, left)) in stamps.into_iter().enumerate() {
            assert_eq!(sync, report(n as u16));
            let Departure::Kernel(at) = left else {
                panic!("{left:?}")
            };
            let (before, after) = calls[n];
            assert!((before..=after + 60_000).contains(&at), "{n}");
        }
        assert!(recover(&sent.book).waiting.is_empty());
        // Four without a stamp, and no more until one comes.
        sent.withhold_stamps();
        for n in 0..6u16 {
            let mut calls = 0;
            sent.send((Ipv4Addr::LOCALHOST, n), report(n), true, || {
                calls += 1;
                from.send_to(&[0; 44], there)
            })
            .unwrap();
            assert_eq!(calls, i32::from(n < 4), "{n}");
        }
        assert_eq!(wait(&from, &sent).0, []);
    }
}
