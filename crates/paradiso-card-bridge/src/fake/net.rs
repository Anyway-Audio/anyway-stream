// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The network in memory: [`FakeNet`].

use std::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use paradiso::clock::{ClockModel, ClockSource, MediaClock};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::pcm::Encoding;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::receive_session::ReceiveOptions;
use paradiso::receiver::ReceiverStats;
use paradiso::ring::ring;

use crate::fake::FakeCardHandle;
use crate::line::InputFeed;
use crate::main_thread::{Network, Prime, Session, Superseded};
use crate::rt::{Cutter, SendProgress, Sending};
use crate::rules::{names_our_ptp, CardFormat};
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
/// - With [`FakeNet::serve_ptp`], a PTP service in memory, locked from
///   the start on this machine's clock, steady (no jitter), in domain 0:
///   the bridge may start under a policy that follows PTP, and the card
///   is on PTP from the start.
/// - With [`FakeNet::with_streams`], streams in memory: a feed given a
///   description is found and joined at once, as the bridge's own rules
///   decide (its clock, channels and rate), timed by the PTP service in
///   memory if it names it, else by its own clock, which has settled at
///   once. Its packets never stop, and its audio is silence.
///
/// What it does not:
///
/// - No grandmaster to follow and no clock of a stream but this
///   machine's: nothing drifts.
/// - Without [`FakeNet::with_streams`], no streams: none is ever found,
///   and a feed given a description does not start (it stays silent, as
///   one whose stream cannot be joined).
/// - No packets, no announcements, no sockets: a send's description is
///   made up from its name (on 239.69.0.1, from the interface the bridge
///   was started on, `BridgeConfig::interface`, which it reports as its
///   own), at the card's rate and packet.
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
    /// A PTP service in memory, locked: its model.
    ptp: Option<ClockModel>,
    /// Streams in memory: a described feed is found and joined.
    streams: bool,
    /// The description the bridge gave each receive slot.
    described: Mutex<Vec<Option<StreamInfo>>>,
    /// The card's format: what each send is opened at.
    format: Mutex<CardFormat>,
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
        FakeNet::made(card, false, false)
    }

    /// [`FakeNet::new`], with a PTP service in memory (see [`FakeNet`]).
    pub fn serve_ptp(card: &FakeCardHandle) -> FakeNet {
        FakeNet::made(card, true, false)
    }

    /// This network, with streams in memory (see [`FakeNet`]): a feed
    /// given a description is found and joined. Before the bridge starts.
    pub fn with_streams(self) -> FakeNet {
        let ptp = self.shared.ptp.is_some();
        let card = self.shared.card.clone();
        FakeNet::made(&card, ptp, true)
    }

    fn made(card: &FakeCardHandle, ptp: bool, streams: bool) -> FakeNet {
        FakeNet {
            shared: Arc::new(NetShared {
                card: card.clone(),
                log: Mutex::new(Vec::new()),
                fail_passes: AtomicBool::new(false),
                fail_descriptions: AtomicBool::new(false),
                fail_sends: AtomicBool::new(false),
                fail_opens: Mutex::new(None),
                interface: Mutex::new(Ipv4Addr::new(192, 0, 2, 1)),
                ptp: ptp.then(|| ClockModel::fixed(local_now_ns(), net::system_tai_ns())),
                streams,
                described: Mutex::new(Vec::new()),
                format: Mutex::new(CardFormat::DEFAULT),
            }),
        }
    }

    /// Whether it has a PTP service in memory ([`FakeNet::serve_ptp`]).
    pub(crate) fn has_ptp_in_memory(&self) -> bool {
        self.shared.ptp.is_some()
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

/// This machine's clock, as a clock source: the PTP service in memory,
/// and each stream's own clock.
struct Steady(ClockModel);

impl ClockSource for Steady {
    fn clock(&self) -> Option<ClockModel> {
        Some(self.0)
    }
    fn try_clock(&self) -> Option<Option<ClockModel>> {
        Some(Some(self.0))
    }
}

/// A receive session of a [`FakeNet`] with streams in memory: its packets
/// never stop, its own clock has settled at once, and its audio is
/// silence.
pub(crate) struct FakeSession {
    ptp: bool,
    channels: usize,
    media: MediaClock,
    clock: Arc<dyn ClockSource>,
}

impl Session for FakeSession {
    fn timing_is_ptp(&self) -> bool {
        self.ptp
    }
    fn stats(&self) -> ReceiverStats {
        ReceiverStats::default()
    }
    fn late_kept(&self) -> u64 {
        0
    }
    fn last_packet_ns(&self) -> Option<i64> {
        Some(local_now_ns())
    }
    fn stopped(&self) -> bool {
        false
    }
    fn settled(&self) -> bool {
        true
    }
    fn interface_away(&mut self) -> bool {
        false
    }
    fn clock(&self) -> Arc<dyn ClockSource> {
        self.clock.clone()
    }
    fn feed(&self, map: &[u16]) -> InputFeed {
        InputFeed {
            map: map.into(),
            reader: ring(self.channels, 4_800).1,
            media: self.media,
            delay_frames: self.media.sample_rate / 100,
        }
    }
}

impl Network for FakeNet {
    type Session = FakeSession;
    type Send = FakeSend;

    fn interface(&self) -> Ipv4Addr {
        *self
            .shared
            .interface
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
    fn has_ptp(&self) -> bool {
        self.shared.ptp.is_some()
    }
    fn ptp_model(&self) -> Option<ClockModel> {
        self.shared.ptp
    }
    fn ptp_jitter_ns(&self) -> f64 {
        0.0
    }
    fn ptp_grandmaster(&self) -> String {
        match self.shared.ptp {
            Some(_) => "00-00-00-ff-fe-00-00-01".into(),
            None => String::new(),
        }
    }
    fn ptp_follow(&self) -> Option<(String, f64)> {
        if self.shared.fail_passes.load(Ordering::Relaxed) {
            panic!("the network in memory fails inside a pass");
        }
        self.shared.ptp.map(|_| (self.ptp_grandmaster(), 0.0))
    }
    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
        let model = self.shared.ptp?;
        Some(Arc::new(Steady(model)))
    }
    fn find(&self, slot: usize) -> Option<StreamInfo> {
        if !self.shared.streams {
            return None;
        }
        let described = self
            .shared
            .described
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        described.get(slot).cloned().flatten()
    }
    fn describe(&mut self, slot: usize, description: Option<StreamInfo>) {
        if self.shared.fail_descriptions.load(Ordering::Relaxed) {
            panic!("the network in memory fails inside a request");
        }
        let mut described = self
            .shared
            .described
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if described.len() <= slot {
            described.resize(slot + 1, None);
        }
        described[slot] = description;
    }
    fn start(
        &mut self,
        stream: &StreamInfo,
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<FakeSession, String> {
        if !self.shared.streams {
            return Err("no streams on a network in memory".into());
        }
        // As the library decides: PTP when handed the service, locked,
        // and not asked for the stream's own clock.
        let ptp = with_ptp
            && !options.stream_clock
            && self.shared.ptp.is_some()
            && names_our_ptp(&stream.ref_clock, 0);
        self.log_lock().push(format!("joined {}", stream.name));
        Ok(FakeSession {
            ptp,
            channels: stream.channels as usize,
            media: MediaClock {
                sample_rate: stream.sample_rate,
                offset: stream.media_clock_offset.unwrap_or(0),
            },
            clock: Arc::new(Steady(ClockModel::fixed(
                local_now_ns(),
                net::system_tai_ns(),
            ))),
        })
    }
    fn set_format(&mut self, format: CardFormat) {
        *self
            .shared
            .format
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = format;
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
        let format = *self
            .shared
            .format
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut description = stream(&spec.name);
        description.origin = Network::interface(self);
        description.sample_rate = format.rate();
        description.frames_per_packet = format.packet_frames();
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
