// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The multicast groups heard announced over SAP, so that a stream is
//! never sent to one of them, and the choice of a group for a stream.

use std::collections::BTreeSet;
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use paradiso::discovery::{Directory, Event};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::sap;
use paradiso::proto::sdp::StreamInfo;

pub use crate::wire::{is_send_group, MAX_HEARD};

/// How long SAP is listened to before the first stream's group is
/// picked: announcements can be 30 s apart.
pub const SAP_WAIT: Duration = Duration::from_secs(35);
/// The most groups this side keeps of what it heard itself.
pub const MAX_KEPT: usize = 4096;
/// Random tries before every group is looked at in turn.
const TRIES: u32 = 4096;

/// Whether a peer may say it heard `group`: a multicast group in
/// 239.0.0.0/8, the administratively scoped range AES67 streams use.
pub fn is_heard_group(group: Ipv4Addr) -> bool {
    group.octets()[0] == 239
}

/// A group for a stream, in 239.69.192.1 to 239.69.254.254
/// ([`is_send_group`]), never one `heard` says was heard: picked at
/// random, then, if every try met a heard one, the first free one from
/// where the last try landed. None if every group was heard.
pub fn pick_group(
    random: &mut impl FnMut() -> u64,
    heard: impl Fn(Ipv4Addr) -> bool,
) -> Option<Ipv4Addr> {
    let group = |n: u64| Ipv4Addr::new(239, 69, 192 + (n % 63) as u8, 1 + ((n / 63) % 254) as u8);
    let mut word = 0;
    for _ in 0..TRIES {
        word = random();
        let candidate = Ipv4Addr::new(
            239,
            69,
            192 + (word % 63) as u8,
            1 + ((word >> 8) % 254) as u8,
        );
        if !heard(candidate) {
            return Some(candidate);
        }
    }
    let count = 63 * 254;
    (0..count)
        .map(|n| group((word % count + n) % count))
        .find(|candidate| !heard(*candidate))
}

/// The groups a peer said it heard: at most [`MAX_HEARD`], each in
/// 239.0.0.0/8.
#[derive(Debug, Clone, Default)]
pub struct PeerHeard {
    groups: BTreeSet<Ipv4Addr>,
}

impl PeerHeard {
    /// Adds groups; any outside 239.0.0.0/8, or more than [`MAX_HEARD`]
    /// in all, is refused, and nothing of that call is kept.
    pub fn add(&mut self, groups: &[Ipv4Addr]) -> Result<(), String> {
        if let Some(bad) = groups.iter().find(|g| !is_heard_group(**g)) {
            return Err(format!("{bad} is not a group in 239.0.0.0/8"));
        }
        let new: BTreeSet<Ipv4Addr> = groups
            .iter()
            .copied()
            .filter(|g| !self.groups.contains(g))
            .collect();
        if self.groups.len() + new.len() > MAX_HEARD {
            return Err(format!("more than {MAX_HEARD} groups said to be heard"));
        }
        self.groups.extend(new);
        Ok(())
    }

    pub fn contains(&self, group: Ipv4Addr) -> bool {
        self.groups.contains(&group)
    }

    pub fn len(&self) -> usize {
        self.groups.len()
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
}

struct Inner {
    groups: BTreeSet<Ipv4Addr>,
    began: Instant,
}

/// The groups this side has heard announced over SAP since it started
/// listening, any port: shared between the listening thread and the
/// steps.
#[derive(Clone)]
pub struct Heard {
    inner: Arc<Mutex<Inner>>,
}

impl Default for Heard {
    fn default() -> Self {
        Heard::new()
    }
}

impl Heard {
    /// An empty set, listened for from now.
    pub fn new() -> Heard {
        Heard {
            inner: Arc::new(Mutex::new(Inner {
                groups: BTreeSet::new(),
                began: Instant::now(),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Notes the multicast groups of announced streams, up to
    /// [`MAX_KEPT`].
    pub fn take(&self, streams: &[StreamInfo]) {
        let mut inner = self.lock();
        for stream in streams {
            if stream.destination.is_multicast() && inner.groups.len() < MAX_KEPT {
                inner.groups.insert(stream.destination);
            }
        }
    }

    pub fn contains(&self, group: Ipv4Addr) -> bool {
        self.lock().groups.contains(&group)
    }

    pub fn groups(&self) -> Vec<Ipv4Addr> {
        self.lock().groups.iter().copied().collect()
    }

    /// Whether it holds [`MAX_KEPT`] groups and takes no more.
    pub fn full(&self) -> bool {
        self.lock().groups.len() >= MAX_KEPT
    }

    /// How long SAP has been listened to.
    pub fn listening_for(&self) -> Duration {
        self.lock().began.elapsed()
    }
}

/// Listens to SAP on an interface (listening only: it sends nothing) and
/// notes what it hears in a [`Heard`], until stopped or dropped.
pub struct SapListener {
    pub heard: Heard,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SapListener {
    pub fn start(interface: Ipv4Addr) -> io::Result<SapListener> {
        let socket = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)?;
        let heard = Heard::new();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (heard, stop) = (heard.clone(), stop.clone());
            std::thread::Builder::new()
                .name("bench-sap".into())
                .spawn(move || {
                    let mut directory = Directory::new();
                    let mut buf = [0u8; 4096];
                    while !stop.load(Ordering::Relaxed) {
                        // A timeout every 50 ms, to look at the flag.
                        let length = match socket.recv_from(&mut buf) {
                            Ok((length, _)) => length,
                            Err(error) if net::is_timeout(&error) => continue,
                            Err(_) => {
                                std::thread::sleep(Duration::from_millis(50));
                                continue;
                            }
                        };
                        if let Some(Event::Added(session)) =
                            directory.handle_packet(&buf[..length], local_now_ns())
                        {
                            heard.take(&session.streams);
                        }
                        directory.expire(local_now_ns());
                    }
                })?
        };
        Ok(SapListener {
            heard,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for SapListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_is_picked_in_the_range_and_never_one_heard() {
        let heard: BTreeSet<Ipv4Addr> = (1..=254).map(|d| Ipv4Addr::new(239, 69, 200, d)).collect();
        let mut n = 0u64;
        // A source that keeps landing on 239.69.200.x, then elsewhere.
        let mut random = || {
            n += 1;
            if n < 50 {
                8 // 192 + 8 % 63 = 200, 1 + (8 >> 8) % 254 = 1: 239.69.200.1
            } else {
                n * 0x9e37_79b9
            }
        };
        let group = pick_group(&mut random, |g| heard.contains(&g)).unwrap();
        assert!(is_send_group(group), "{group}");
        assert!(!heard.contains(&group));
        // Every group heard: none is picked.
        assert_eq!(pick_group(&mut || 5, |_| true), None);
        // A random word near the top of u64 does not overflow the scan.
        assert_eq!(pick_group(&mut || u64::MAX, |_| true), None);
        let after_max = pick_group(&mut || u64::MAX, |g| g != Ipv4Addr::new(239, 69, 192, 1));
        assert_eq!(after_max, Some(Ipv4Addr::new(239, 69, 192, 1)));
        for _ in 0..1_000 {
            let g = pick_group(&mut crate::stream::random_u64, |_| false).unwrap();
            assert!(is_send_group(g), "{g}");
        }
    }

    #[test]
    fn what_a_peer_says_it_heard_is_bounded_and_checked() {
        let mut peer = PeerHeard::default();
        assert!(peer.add(&[Ipv4Addr::new(239, 69, 200, 1)]).is_ok());
        assert!(peer.add(&[Ipv4Addr::new(239, 69, 200, 1)]).is_ok(), "again");
        assert_eq!(peer.len(), 1);
        assert!(peer.add(&[Ipv4Addr::new(224, 0, 1, 129)]).is_err());
        assert!(peer.add(&[Ipv4Addr::new(192, 0, 2, 1)]).is_err());
        let many: Vec<Ipv4Addr> = (0..MAX_HEARD as u32 - 1)
            .map(|n| Ipv4Addr::from(0xef00_0000 | (n + 2)))
            .collect();
        assert!(peer.add(&many).is_ok());
        assert_eq!(peer.len(), MAX_HEARD);
        let error = peer.add(&[Ipv4Addr::new(239, 1, 1, 1)]).unwrap_err();
        assert!(error.contains("256"), "{error}");
        assert!(peer.contains(Ipv4Addr::new(239, 69, 200, 1)));
        assert!(is_heard_group(Ipv4Addr::new(239, 0, 0, 0)));
        assert!(!is_heard_group(Ipv4Addr::new(238, 255, 255, 255)));
    }

    #[test]
    fn announcements_are_taken_and_the_set_is_bounded() {
        let set = Heard::new();
        assert!(set.listening_for() < Duration::from_secs(1));
        let stream = |destination| paradiso::proto::sdp::StreamInfo {
            destination,
            ..crate::stream::tests::stream_info()
        };
        set.take(&[
            stream(Ipv4Addr::new(239, 69, 230, 4)),
            stream(Ipv4Addr::new(192, 0, 2, 9)),
        ]);
        assert!(set.contains(Ipv4Addr::new(239, 69, 230, 4)));
        // Unicast is no group.
        assert_eq!(set.groups(), vec![Ipv4Addr::new(239, 69, 230, 4)]);
        for n in 0..(MAX_KEPT as u32 + 10) {
            set.take(&[stream(Ipv4Addr::from(0xef45_0000 | n))]);
        }
        assert_eq!(set.groups().len(), MAX_KEPT);
        assert!(set.full());
    }
}
