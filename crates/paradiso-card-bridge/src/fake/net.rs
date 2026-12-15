// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The network in memory: [`FakeNet`].

use std::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use paradiso::clock::{ClockModel, ClockSource};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::pcm::Encoding;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::receive_session::ReceiveOptions;
use paradiso::receiver::ReceiverStats;

use crate::fake::FakeCardHandle;
use crate::line::InputFeed;
use crate::main_thread::{Network, Prime, Session, Superseded};
use crate::rt::{Cutter, SendProgress, Sending};
use crate::state::SendSpec;

/// A network in memory, for
/// [`Owned::start_in_memory`](crate::Owned::start_in_memory): the bridge
/// runs on it as on a real one, and nothing leaves the process.
///
/// What it does:
///
/// - Opens each send at once, when the bridge opens it (it has a clock:
///   [`ClockPolicy::Mac`](crate::ClockPolicy::Mac)). The real-time thread
///   drives it, a packet a millisecond, so its packet count rises; the
///   pacing shows the send is alive and nothing more (each of its sends
///   waits on every packet, where a real pass waits for the first send's
///   alone, and none is ever late), so read no timing from it.
/// - Withdraws a send as it drops, as a real one is withdrawn: noted in
///   [`FakeNet::sends`] and in its card's
///   [`FakeCardHandle::release_order`].
/// - Records each send it opened and withdrew ([`FakeNet::sends`]).
///
/// What it does not:
///
/// - No PTP service and no grandmaster: the bridge is started on the
///   system's own clock.
/// - No streams: none is ever found, and a feed given a description does
///   not start (it stays silent, as one whose stream cannot be joined).
/// - No packets, no announcements, no sockets: a send's description is
///   made up from its name (on 239.69.0.1, from the interface the bridge
///   was started on, `BridgeConfig::interface`, which it reports as its
///   own).
///
/// Clones are the same network. Outside the crate's stability promise, as
/// all of [`crate::fake`].
#[derive(Clone)]
pub struct FakeNet {
    shared: Arc<NetShared>,
}

struct NetShared {
    card: FakeCardHandle,
    log: Mutex<Vec<String>>,
    /// The bridge's tests' switches: a pass, a description, or a send on
    /// the real-time thread fails (panics).
    fail_passes: AtomicBool,
    fail_descriptions: AtomicBool,
    fail_sends: AtomicBool,
    /// The bridge's tests' switch: each send opened fails, in these words.
    fail_opens: Mutex<Option<String>>,
    /// The interface the bridge was started on (`BridgeConfig::interface`).
    interface: Mutex<Ipv4Addr>,
}

impl fmt::Debug for FakeNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeNet").finish_non_exhaustive()
    }
}

impl FakeNet {
    /// A network in memory for a bridge on `card`: its sends' withdrawals
    /// go into the card's [`FakeCardHandle::release_order`] too.
    pub fn new(card: &FakeCardHandle) -> FakeNet {
        FakeNet {
            shared: Arc::new(NetShared {
                card: card.clone(),
                log: Mutex::new(Vec::new()),
                fail_passes: AtomicBool::new(false),
                fail_descriptions: AtomicBool::new(false),
                fail_sends: AtomicBool::new(false),
                fail_opens: Mutex::new(None),
                interface: Mutex::new(Ipv4Addr::new(192, 0, 2, 1)),
            }),
        }
    }

    /// What its sends did, in order: `"opened S"` for send `S` opened,
    /// `"withdrawn S"` when it dropped while announced, `"left S"` when it
    /// dropped left announced (superseded by a newer send of the same
    /// stream).
    pub fn sends(&self) -> Vec<String> {
        self.log_lock().clone()
    }

    /// From now on the bridge's main thread panics in its next pass.
    #[cfg(test)]
    pub(crate) fn fail_passes(&self) {
        self.shared.fail_passes.store(true, Ordering::Relaxed);
    }

    /// From now on a feed described panics the main thread.
    #[cfg(test)]
    pub(crate) fn fail_descriptions(&self) {
        self.shared.fail_descriptions.store(true, Ordering::Relaxed);
    }

    /// From now on each send ends the real-time thread by unwinding,
    /// quietly (no panic message), on its next packet.
    #[cfg(test)]
    pub(crate) fn fail_sends(&self) {
        self.shared.fail_sends.store(true, Ordering::Relaxed);
    }

    /// The interface it reports from now on: the one the bridge is
    /// started on ([`Owned::start_in_memory`](crate::Owned::start_in_memory)).
    pub(crate) fn set_interface(&self, interface: Ipv4Addr) {
        *self
            .shared
            .interface
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = interface;
    }

    /// From now on each send opened fails with `error` (none: opens again).
    #[cfg(test)]
    pub(crate) fn fail_opens(&self, error: Option<&str>) {
        *self
            .shared
            .fail_opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = error.map(str::to_string);
    }

    fn log_lock(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.shared
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// A send of a [`FakeNet`]: see there for its pacing (liveness only).
pub(crate) struct FakeSend {
    name: String,
    net: FakeNet,
    sent: u64,
    next_ns: Option<i64>,
    left: bool,
}

impl Superseded for FakeSend {
    fn leave_announced(&mut self) {
        self.left = true;
    }
}

impl Prime for FakeSend {
    fn prime(&mut self, _: i64) {}
}

impl Sending for FakeSend {
    /// Waits for its own next millisecond, every call: liveness only (a
    /// real pass waits for its first send's packet alone; this one is
    /// never late, so the catch-up path never runs on it).
    fn send_next(&mut self, _: &Cutter<'_>) -> SendProgress {
        if self.net.shared.fail_sends.load(Ordering::Relaxed) {
            std::panic::resume_unwind(Box::new("a send in memory fails"));
        }
        let due = *self
            .next_ns
            .get_or_insert_with(|| local_now_ns() + 1_000_000);
        net::sleep_until(due);
        self.next_ns = Some(due + 1_000_000);
        self.sent += 1;
        SendProgress {
            sent: self.sent,
            late_ns: 0,
        }
    }
}

impl Drop for FakeSend {
    fn drop(&mut self) {
        let what = if self.left { "left" } else { "withdrawn" };
        let entry = format!("{what} {}", self.name);
        if !self.left {
            self.net.shared.card.note_released(entry.clone());
        }
        self.net.log_lock().push(entry);
    }
}

/// A receive session of a [`FakeNet`]: never started (no streams).
pub(crate) struct NoSession;

impl Session for NoSession {
    fn timing_is_ptp(&self) -> bool {
        unreachable!("a network in memory starts no stream")
    }
    fn stats(&self) -> ReceiverStats {
        unreachable!("a network in memory starts no stream")
    }
    fn last_packet_ns(&self) -> Option<i64> {
        unreachable!("a network in memory starts no stream")
    }
    fn stopped(&self) -> bool {
        unreachable!("a network in memory starts no stream")
    }
    fn settled(&self) -> bool {
        unreachable!("a network in memory starts no stream")
    }
    fn interface_away(&mut self) -> bool {
        unreachable!("a network in memory starts no stream")
    }
    fn clock(&self) -> Arc<dyn ClockSource> {
        unreachable!("a network in memory starts no stream")
    }
    fn feed(&self, _: &[u16]) -> InputFeed {
        unreachable!("a network in memory starts no stream")
    }
}

impl Network for FakeNet {
    type Session = NoSession;
    type Send = FakeSend;

    fn interface(&self) -> Ipv4Addr {
        *self
            .shared
            .interface
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
    fn has_ptp(&self) -> bool {
        false
    }
    fn ptp_model(&self) -> Option<ClockModel> {
        None
    }
    fn ptp_jitter_ns(&self) -> f64 {
        0.0
    }
    fn ptp_grandmaster(&self) -> String {
        String::new()
    }
    fn ptp_follow(&self) -> Option<(String, f64)> {
        if self.shared.fail_passes.load(Ordering::Relaxed) {
            panic!("the network in memory fails inside a pass");
        }
        None
    }
    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
        None
    }
    fn find(&self, _: usize) -> Option<StreamInfo> {
        None
    }
    fn describe(&mut self, _: usize, _: Option<StreamInfo>) {
        if self.shared.fail_descriptions.load(Ordering::Relaxed) {
            panic!("the network in memory fails inside a request");
        }
    }
    fn start(&mut self, _: &StreamInfo, _: bool, _: ReceiveOptions) -> Result<NoSession, String> {
        Err("no streams on a network in memory".into())
    }
    fn open_send(
        &mut self,
        spec: &SendSpec,
        _: bool,
        _: ClockModel,
    ) -> Result<(FakeSend, StreamInfo), String> {
        let failing = self
            .shared
            .fail_opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(error) = failing {
            return Err(error);
        }
        self.log_lock().push(format!("opened {}", spec.name));
        let send = FakeSend {
            name: spec.name.clone(),
            net: self.clone(),
            sent: 0,
            next_ns: None,
            left: false,
        };
        let mut description = stream(&spec.name);
        description.origin = Network::interface(self);
        Ok((send, description))
    }
}

/// A stream's description made up from its name: two channels of L24 on
/// 239.69.0.1:5004, from 192.0.2.1.
pub(crate) fn stream(name: &str) -> StreamInfo {
    StreamInfo {
        name: name.into(),
        origin: Ipv4Addr::new(192, 0, 2, 1),
        session_id: 1,
        session_version: 1,
        destination: Ipv4Addr::new(239, 69, 0, 1),
        port: 5004,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: 48,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(0),
        source: None,
    }
}
