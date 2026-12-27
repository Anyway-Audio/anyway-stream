// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The look before two networks are joined: who gives the time in each, how
//! far the two times are apart, and whose would win in the other network.
//!
//! A [`PtpLook`] only listens. It sends no PTP message; the system sends the
//! group membership reports that any listener needs. It takes nothing from a
//! PTP program that runs beside it, for its sockets hear the PTP group alone.
//!
//! What is compared is what would be sent: a computer that passes a clock's
//! time on says one step more, and no better than within 1 ms
//! ([`LeaderSeen::passed_on`]). So a clock that wins against another where
//! both are heard as they are may lose behind such a computer.

use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::foot::Foot;
use crate::net;
use crate::proto::ptp::{self, Announce, ClockIdentity, Message, PortIdentity};
use crate::ptp_heard::{self, Clocks, LONG_LOOK_NS, LOOK_NS};

/// clockAccuracy "within 1 ms" (IEEE 1588-2019 Table 5): the best that is
/// said of time passed on with software stamps.
pub(crate) const WITHIN_1_MS: u8 = 0x29;
/// The PTP domains kept apart at once.
const DOMAINS: usize = 8;

/// The clock that leads a network, in one PTP domain. More fields may come.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaderSeen {
    /// The PTP domain.
    pub domain: u8,
    /// The port that sends its messages.
    pub port: PortIdentity,
    /// Its last Announce.
    pub announce: Announce,
    /// The clocks the time has come through, when it says (IEEE 1588-2019
    /// 16.2).
    pub path: Vec<ClockIdentity>,
    /// Its time less this computer's local clock
    /// ([`crate::net::local_now_ns`]), ns: two leaders' are compared by
    /// [`LeaderSeen::ahead_of`]. The way from the clock to here is not taken
    /// off. `None` for one that announces and sends no Syncs: it leads, and
    /// gives no time.
    pub ahead_ns: Option<i64>,
}

/// Which clock the other network would follow, if this computer gave it
/// home's time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Winner {
    /// Home's: it can be joined as it is.
    Home,
    /// Its own: home's has to be made the preferred one first.
    Other,
    /// Both have one grandmaster already: there is no clock to join.
    SameClock,
    /// The very port that leads home is heard there: both of this
    /// computer's cables are in one network.
    OneNetwork,
}

impl LeaderSeen {
    /// What a computer that passes this clock's time on announces: one step
    /// more, and an accuracy no better than within 1 ms.
    pub fn passed_on(&self) -> Announce {
        passed_on(&self.announce, WITHIN_1_MS)
    }

    /// How far this clock's time is ahead of `other`'s, ns: what the other's
    /// network jumps by when it goes over to this one's. `None` when one of
    /// them gives no time.
    pub fn ahead_of(&self, other: &LeaderSeen) -> Option<i64> {
        Some(self.ahead_ns?.saturating_sub(other.ahead_ns?))
    }

    /// Whose time the network that `there` leads would follow, if the
    /// computer `joiner` gave it this clock's time.
    pub fn against(&self, joiner: ClockIdentity, there: &LeaderSeen) -> Winner {
        if self.port == there.port {
            return Winner::OneNetwork;
        }
        if self.announce.grandmaster == there.announce.grandmaster {
            return Winner::SameClock;
        }
        let ours = PortIdentity {
            clock: joiner,
            port: 2,
        };
        match ptp_heard::order((&self.passed_on(), ours), (&there.announce, there.port)) {
            std::cmp::Ordering::Less => Winner::Home,
            _ => Winner::Other,
        }
    }
}

/// `announce` as a clock one step further passes it on, whose own part keeps
/// the time to `accuracy` (a clockAccuracy: larger is worse).
pub(crate) fn passed_on(announce: &Announce, accuracy: u8) -> Announce {
    Announce {
        origin_ns: 0,
        steps_removed: announce.steps_removed.saturating_add(1),
        clock_accuracy: announce.clock_accuracy.max(accuracy),
        ..*announce
    }
}

/// Listens for PTP clocks on one foot, in every domain. Stops when dropped.
pub struct PtpLook {
    looked: Arc<Mutex<Looked>>,
    stop: Arc<AtomicBool>,
    foot: Foot,
}

struct Looked {
    since_ns: i64,
    networks: Vec<(u8, Clocks)>,
}

fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl PtpLook {
    /// Begins to listen on `foot`. Fails when the PTP ports may not be opened
    /// (they are below 1024), and with [`io::ErrorKind::Unsupported`]
    /// elsewhere than on Linux.
    pub fn start(foot: &Foot) -> io::Result<PtpLook> {
        let sockets = open(foot)?;
        let looked = Arc::new(Mutex::new(Looked {
            since_ns: net::local_now_ns(),
            networks: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let look = PtpLook {
            looked: looked.clone(),
            stop: stop.clone(),
            foot: foot.clone(),
        };
        let foot = foot.clone();
        std::thread::Builder::new()
            .name("ptp-look".into())
            .spawn(move || listen(foot, sockets, &looked, &stop))?;
        Ok(look)
    }

    /// The foot it was started on.
    pub fn foot(&self) -> &Foot {
        &self.foot
    }

    /// The clock that leads in each PTP domain, by its number: of those that
    /// give time the best, or, when none does, the best that announces.
    pub fn leaders(&self) -> Vec<LeaderSeen> {
        let now = net::local_now_ns();
        let looked = recover(&self.looked);
        let mut leaders: Vec<LeaderSeen> = looked
            .networks
            .iter()
            .filter_map(|(domain, clocks)| leader(*domain, clocks, now))
            .collect();
        leaders.sort_by_key(|leader| leader.domain);
        leaders
    }

    /// Whether it has listened long enough to say who leads: 6 s, or up to 48
    /// while a clock sends Syncs whose Announces have not come yet (they may
    /// be 16 s apart).
    pub fn done(&self) -> bool {
        let now = net::local_now_ns();
        let looked = recover(&self.looked);
        let long = now - looked.since_ns;
        let waits = looked.networks.iter().any(|(_, c)| c.unannounced(now));
        long >= LONG_LOOK_NS || (long >= LOOK_NS && !waits)
    }
}

impl Drop for PtpLook {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn leader(domain: u8, clocks: &Clocks, now_ns: i64) -> Option<LeaderSeen> {
    let best = clocks.followed(now_ns, |_, _| false).or_else(|| {
        let port = |h: &ptp_heard::Heard| h.port;
        let announcing = clocks.counting(now_ns);
        announcing
            .min_by(|(a, x), (b, y)| {
                ptp_heard::order((&x.announce, port(a)), (&y.announce, port(b)))
            })
            .map(|(heard, _)| heard)
    })?;
    let said = best.said.as_ref()?;
    Some(LeaderSeen {
        domain,
        port: best.port,
        announce: said.announce,
        path: said.path.clocks().to_vec(),
        ahead_ns: best.ahead_ns().filter(|_| best.gives_time(now_ns)),
    })
}

fn open(foot: &Foot) -> io::Result<[UdpSocket; 2]> {
    let open = |port| foot.open(ptp::MULTICAST, port, false);
    Ok([open(ptp::EVENT_PORT)?, open(ptp::GENERAL_PORT)?])
}

/// How often it is asked whether the foot is still the same interface.
const FOOT_CHECK_NS: i64 = 500_000_000;

fn listen(mut foot: Foot, mut sockets: [UdpSocket; 2], looked: &Mutex<Looked>, stop: &AtomicBool) {
    let mut buf = [0u8; 1500];
    let mut check_ns = net::local_now_ns() + FOOT_CHECK_NS;
    while !stop.load(Ordering::Relaxed) {
        let now = net::local_now_ns();
        if now >= check_ns {
            check_ns = now + FOOT_CHECK_NS;
            // Made again, the interface has another index, and the sockets
            // hear nothing: look again from the start.
            let again = Foot::at(foot.address)
                .ok()
                .filter(|f| f.index != foot.index);
            if let Some((again, new)) = again.and_then(|f| open(&f).ok().map(|s| (f, s))) {
                foot = again;
                sockets = new;
                let mut looked = recover(looked);
                looked.since_ns = now;
                looked.networks.clear();
            }
        }
        let both = [&sockets[0], &sockets[1]];
        let Ok(Some(ready)) = net::wait_readable(&both, Duration::from_millis(50)) else {
            continue;
        };
        let Ok((received, _, on)) = net::recv_addressed_on(&sockets[ready], &mut buf) else {
            // Its interface may be gone.
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        if on != Some(foot.index) {
            continue;
        }
        let message = &buf[..received.length];
        let Some((header, body)) = ptp_heard::read(message) else {
            continue;
        };
        if !matches!(
            body,
            Message::Announce(_) | Message::Sync { .. } | Message::FollowUp { .. }
        ) {
            continue;
        }
        let mut looked = recover(looked);
        let known = looked
            .networks
            .iter()
            .position(|(d, _)| *d == header.domain);
        let at = match known {
            Some(at) => at,
            None if looked.networks.len() < DOMAINS => {
                let clocks = Clocks::new(header.domain);
                looked.networks.push((header.domain, clocks));
                looked.networks.len() - 1
            }
            None => continue,
        };
        looked.networks[at]
            .1
            .hear(message, &header, &body, received.arrival_ns);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(last: u8, priority1: u8, class: u8, accuracy: u8) -> LeaderSeen {
        let clock = ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, last]);
        LeaderSeen {
            domain: 110,
            port: PortIdentity { clock, port: 1 },
            announce: Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1,
                clock_class: class,
                clock_accuracy: accuracy,
                variance: 0xffff,
                priority2: 128,
                grandmaster: clock,
                steps_removed: 0,
                time_source: 0xa0,
            },
            path: Vec::new(),
            ahead_ns: Some(0),
        }
    }

    const JOINER: ClockIdentity = ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 0x40]);

    /// The table of the trials of 2026-12-26 with linuxptp's ptp4l as the
    /// joiner: which of three home clocks wins against four devices.
    #[test]
    fn the_look_says_who_won_in_the_trials() {
        let engine = |last, priority1| seen(last, priority1, 248, 0xfe);
        let homes = [engine(0x10, 250), seen(0x10, 128, 6, 0x21), engine(0x10, 1)];
        // A device at 249, one at 128, an engine at 249 and one at 250, its
        // identity above home's and below it.
        let others = [
            engine(0x20, 249),
            engine(0x20, 128),
            engine(0x21, 249),
            engine(0x21, 250),
            engine(0x01, 250),
        ];
        let won = |home: &LeaderSeen| {
            others
                .each_ref()
                .map(|other| home.against(JOINER, other) == Winner::Home)
        };
        assert_eq!(won(&homes[0]), [false, false, false, true, false]);
        assert_eq!(won(&homes[1]), [true; 5]);
        assert_eq!(won(&homes[2]), [true; 5]);
    }

    #[test]
    fn what_is_compared_is_what_would_be_sent() {
        // Two clocks on GNSS, home's the better by its accuracy.
        let home = seen(0x10, 128, 6, 0x20);
        let there = seen(0x20, 128, 6, 0x21);
        let as_heard = ptp_heard::order((&home.announce, home.port), (&there.announce, there.port));
        assert_eq!(as_heard, std::cmp::Ordering::Less);
        // Passed on it is within 1 ms, and loses.
        assert_eq!(home.passed_on().clock_accuracy, WITHIN_1_MS);
        assert_eq!(home.against(JOINER, &there), Winner::Other);
        // One that says worse of itself stays as bad.
        assert_eq!(seen(1, 1, 248, 0xfe).passed_on().clock_accuracy, 0xfe);
    }

    #[test]
    fn one_clock_and_one_network_are_told() {
        let home = seen(0x10, 128, 6, 0x20);
        assert_eq!(home.against(JOINER, &home), Winner::OneNetwork);
        // The same grandmaster behind another computer.
        let mut there = seen(0x30, 128, 6, 0x29);
        there.announce = home.passed_on();
        assert_eq!(home.against(JOINER, &there), Winner::SameClock);
        there.ahead_ns = Some(-3_200_000_000);
        assert_eq!(home.ahead_of(&there), Some(3_200_000_000));
        there.ahead_ns = None;
        assert_eq!(home.ahead_of(&there), None);
    }
}
