// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The real-time thread of a program that owns a sound card (the Anyway Stream
//! sound card on macOS, through `mac::RtCard`) and runs AES67 receives onto
//! its inputs and sends from its outputs at once, with the card following the
//! network's clock (`anyway card` is one).
//!
//! Two threads. A real-time thread owns the card, the [`Line`], the input
//! feeds, the output history and the send sessions: each millisecond it
//! publishes the card's clock, writes the inputs, reads the outputs and
//! sends the packets ([`Engine`], [`run_engine`]). The main thread looks for
//! streams, starts and stops the receive sessions, watches the PTP lock and
//! says what it did ([`main_thread`](crate::main_thread)). They talk through
//! two bounded queues, `std::sync::mpsc::sync_channel` used only with
//! `try_send` and `try_recv`: its slots are allocated when it is made, and with no thread
//! ever blocked on it neither call takes a lock. Both are sized from the
//! capacity the program fixes at start ([`Capacity`], [`queue_sizes`]):
//! the receive slots a feed may take and the send slots a send may take.
//! Every table the real-time thread keeps is allocated to that capacity
//! before it starts. What the main thread cannot send yet waits in
//! its [`Outbox`], in order, and is never dropped. What the real-time thread
//! cannot hand back yet waits in its [`HandBack`], which has room for all
//! that one command can hand back; the real-time thread takes no command
//! while it holds anything, so it never has to drop (free) an item itself.
//! A feed's ring reader is made on the main thread; feeds, clocks and sends
//! the real-time thread lets go of are sent back to be dropped there.
//! Counters go the other way through atomics ([`Shared`]).
//!
//! The engine's own work allocates nothing and takes no lock, and asks no
//! more of the card than its [`CardIo`] methods, which are real-time safe
//! (the Mac's card reads its time with the layout's real-time read, which
//! gives up after a few tries rather than spin). The send sessions it
//! drives are the library's, used as `anyway send` uses them. Once a
//! session's first packet has gone (the main thread sends it: [`Prime`]),
//! [`SendSession::send_next`] allocates and frees nothing, SAP announcements
//! and the clock service's reads included: the library's
//! `anyway-stream/tests/send_no_alloc.rs` proves it with the announcement
//! schedule run fast, and `send_no_alloc_clock.rs` with a PTP clock service,
//! and this crate's `tests/rt_no_alloc.rs` proves the whole real-time thread
//! (feeds, sends, this machine's clock, a stream's and PTP, 48, 96 and
//! 44.1 kHz, a stream's silence and return, a send's interface away and
//! back) allocates and frees nothing over a run of about ten seconds. What
//! none of them runs is a change of grandmaster, which rebuilds the
//! stream's description (unverified: it may allocate).
//!
//! Nothing here names a card: the engine and its run loop take any
//! [`CardIo`] that can [`Reattach`], and are built and tested on every
//! system. What needs the Mac's card or the Mach host clock is in `mac`.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Duration;

use anyway_stream::anchor::ReceiveEvent;
use anyway_stream::clock::{ClockModel, ClockSource, MediaClock};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::output_guard::{GuardCounters, OutputLimit};
use anyway_stream::receive_session::{Health, ReceiveSession, Timing};
use anyway_stream::receiver::ReceiverStats;
use anyway_stream::send_session::{PacketSource, SendSession};
use anyway_stream::sleep::{self, SleepCursor};

use crate::line::{
    assemble_inputs, CardIo, InputFeed, Line, LineState, OutputHistory, Reattach, Stale, NO_INPUT,
};
use crate::main_thread::{Prime, Session, Superseded};
use crate::rules::{after_reattach, AfterStale, CardFormat, Stopped};
use crate::state::BridgeError;

#[cfg(target_os = "macos")]
use crate::mac::leave_real_time;

/// How far, in frames, a packet carries card output behind the card frame
/// of its timestamp, on a card of `output_lag`
/// ([`crate::line::CardIo::output_lag`]) running at `format`:
/// the output lag and the engine's margin (two packets, at least 2 ms:
/// [`CardFormat::margin_frames`]), so the history was read that far a tick
/// before. 144 on the Mac's card (at 48 kHz in 1 ms packets).
pub(crate) fn send_behind(output_lag: u32, format: CardFormat) -> i64 {
    output_lag as i64 + format.margin_frames() as i64
}

/// The least delay, in frames, a receive is read at on a card of
/// `input_lead` ([`crate::line::CardIo::input_lead`]) running at
/// `format`: the input lead, a packet of the card's packet time (a
/// packet's first frame cannot arrive before its last has been sent, a
/// packet later), and 2 ms beyond that for the packet to be late by. A
/// feed sent in longer packets than the card's is read later by the
/// difference ([`crate::line::feed_least_delay`]), so it keeps the same
/// room. 288 on the Mac's card (6 ms); 480
/// on PipeWire's at 48 kHz, 473 at 44.1 kHz.
///
/// Counting the packet inside the 2 ms, as the engine's margin does for
/// sends ([`CardFormat::margin_frames`]), left 1 ms for lateness in 1 ms
/// packets; a feed read at 44.1 kHz at its default 10 ms on PipeWire's
/// card (441 frames, a lead of 336) had 57 frames (1.3 ms) and heard short
/// silences where 48 kHz (2 ms) heard none.
pub(crate) fn least_delay(input_lead: u32, format: CardFormat) -> u32 {
    input_lead
        .saturating_add(format.packet_frames())
        .saturating_add(format.rate().div_ceil(500))
}
/// How often the real-time thread runs when no send times it.
const TICK_NS: i64 = 1_000_000;
/// Most frames one write to or read from the card covers (a longer
/// stretch is written or read in blocks of it).
const MAX_BLOCK: usize = 960;

/// The slots the real-time thread has room for, fixed at start: `feeds`
/// receive slots (a feed each) and `sends` send slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Capacity {
    /// Feeds at once.
    pub feeds: usize,
    /// Sends at once.
    pub sends: usize,
}

impl Capacity {
    /// The most feeds, and the most sends, a bridge has room for. Nothing
    /// in the bridge's queues or tables is bound lower (each is sized from
    /// the capacity, before the real-time thread starts); the bound keeps
    /// what a host's numbers allocate within reason: a card has at most
    /// 256 inputs a side today, and each feed heard takes one of them.
    pub const MOST_EACH: usize = 256;

    /// Room for `feeds` feeds and `sends` sends at once:
    /// [`BridgeError::Spec`] for more than [`Capacity::MOST_EACH`] of
    /// either. (A capacity whose fields are set past it afterwards is
    /// refused at start, the same way.)
    pub fn new(feeds: usize, sends: usize) -> Result<Capacity, BridgeError> {
        Capacity { feeds, sends }.checked()
    }

    /// Itself, if neither side is past [`Capacity::MOST_EACH`].
    pub(crate) fn checked(self) -> Result<Capacity, BridgeError> {
        for (asked, what) in [(self.feeds, "feeds"), (self.sends, "sends")] {
            if asked > Capacity::MOST_EACH {
                return Err(BridgeError::Spec(format!(
                    "room for {asked} {what} asked: the bridge has room for at most {}",
                    Capacity::MOST_EACH
                )));
            }
        }
        Ok(self)
    }
}

/// The room in the queue to the real-time thread, and in the one back. The
/// first holds a takeover (a clock, the sends, a feed for every receive
/// slot) or a command for every slot, with room to spare. The second holds
/// what the real-time thread usually hands back between two of the main
/// thread's drains: two queues' worth of commands each handing back one
/// item, a new clock handing back every feed on the card, and new sends
/// handing back every send and their list. Should it fill all the same (the
/// main thread stalled), the real-time thread keeps what it cannot hand
/// back and takes no command until it has (see [`HandBack`]).
pub(crate) fn queue_sizes(capacity: Capacity) -> (usize, usize) {
    let slots = capacity.feeds + capacity.sends;
    let commands = 2 * slots + 8;
    (commands, 2 * commands + slots + 8)
}

/// Commands for the real-time thread the queue has no room for yet: sent
/// on later passes, in order, and never dropped.
pub(crate) struct Outbox<S = SendSlot> {
    pending: VecDeque<ToEngine<S>>,
}

impl<S> Default for Outbox<S> {
    fn default() -> Outbox<S> {
        Outbox::new()
    }
}

impl<S> Outbox<S> {
    pub(crate) fn new() -> Outbox<S> {
        Outbox {
            pending: VecDeque::new(),
        }
    }

    pub(crate) fn push(&mut self, command: ToEngine<S>) {
        self.pending.push_back(command);
    }

    /// Sends what the queue has room for, oldest first.
    pub(crate) fn flush(&mut self, to: &SyncSender<ToEngine<S>>) {
        while let Some(command) = self.pending.pop_front() {
            match to.try_send(command) {
                Ok(()) => {}
                Err(TrySendError::Full(command) | TrySendError::Disconnected(command)) => {
                    self.pending.push_front(command);
                    return;
                }
            }
        }
    }
}

// ------------------------------------------------------- the real-time side

/// What times the card, on the real-time thread.
pub(crate) enum Clock {
    /// No clock: the card is left on this Mac's clock and inputs are silent.
    None,
    /// This machine's own clock: a model that changes only when the
    /// machine sleeps, moved on by the sleep ([`Engine::resumed`]).
    Fixed(ClockModel),
    /// The PTP service or a stream's own clock. A lock that is lost holds
    /// the last model, but not across a sleep of the machine.
    Source(Arc<dyn ClockSource>),
    /// The last model of a clock that went away, held.
    Held,
}

/// From the main thread to the real-time one. `S` is a send (a type of
/// the tests' own there).
pub(crate) enum ToEngine<S = SendSlot> {
    /// Put this feed on the card for receive `slot` (replacing any it had,
    /// which is handed back). The inputs its map names are taken from every
    /// other slot's feed. A slot past the capacity hands the feed back.
    Feed { slot: usize, feed: InputFeed },
    /// Take receive `slot`'s feed off the card.
    Unfeed(usize),
    /// Follow this clock from now on. Unless it is `Held` the card settles
    /// again (one resync) and every feed is taken off.
    Clock(Clock),
    /// Send these from now on, in slots `0..len`, every other slot emptied;
    /// the ones sent until now are handed back, one by one in slot order,
    /// then the list (holding any past the capacity, never sent). An empty
    /// list stops sending.
    Sends(Vec<S>),
    /// Send this in `slot` from now on, counting its packets (and those
    /// without audio) from 0; the send the slot had is handed back. A slot past the capacity hands
    /// the send back.
    Send { slot: usize, send: S },
    /// Stop the send in `slot` and hand it back.
    Unsend(usize),
}

/// What the real-time thread hands back to be dropped off it. Only the
/// sends are looked at (see [`Main::take_back`](crate::main_thread::Main::take_back)); the rest is carried only so
/// the main thread frees it.
#[allow(dead_code)]
pub(crate) enum Returned<S = SendSlot> {
    Feed(InputFeed),
    Clock(Clock),
    /// The list a [`ToEngine::Sends`] came in, emptied of what was taken.
    Sends(Vec<S>),
    /// The send let go of from `slot`, and why.
    Send {
        slot: usize,
        send: S,
        why: LetGo,
    },
}

/// Why the real-time thread let a send go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LetGo {
    /// By a command for its slot ([`ToEngine::Send`] replacing it,
    /// [`ToEngine::Unsend`]), or never taken (its slot past the capacity):
    /// to be withdrawn at once.
    Removed,
    /// By a new list of sends ([`ToEngine::Sends`], a takeover): newer sends
    /// with the same session ids may follow (see
    /// [`Main::take_back`](crate::main_thread::Main::take_back)).
    Superseded,
}

/// The real-time thread's end of the queue back: what the queue has no
/// room for is kept, in order, and handed back on later passes, never
/// dropped here. Its room is allocated when it is made: enough for all
/// that one command hands back (the old clock and every feed on the card,
/// or every send and their list), and the engine takes a command only
/// while it keeps nothing ([`HandBack::ready`]), so keeping never
/// allocates.
pub(crate) struct HandBack<S = SendSlot> {
    back: SyncSender<Returned<S>>,
    kept: VecDeque<Returned<S>>,
}

impl<S> HandBack<S> {
    pub(crate) fn new(back: SyncSender<Returned<S>>, capacity: Capacity) -> HandBack<S> {
        HandBack {
            back,
            kept: VecDeque::with_capacity(capacity.feeds.max(capacity.sends) + 2),
        }
    }

    /// Hands `item` back, or keeps it when the queue is full (or gone).
    pub(crate) fn give(&mut self, item: Returned<S>) {
        // Behind what it keeps, so that the order holds.
        if !self.kept.is_empty() {
            self.kept.push_back(item);
            return;
        }
        if let Err(TrySendError::Full(item) | TrySendError::Disconnected(item)) =
            self.back.try_send(item)
        {
            self.kept.push_back(item);
        }
    }

    /// Hands back what it kept, as far as the queue has room; then whether
    /// it keeps nothing, so another command may be taken.
    pub(crate) fn ready(&mut self) -> bool {
        while let Some(item) = self.kept.pop_front() {
            match self.back.try_send(item) {
                Ok(()) => {}
                Err(TrySendError::Full(item) | TrySendError::Disconnected(item)) => {
                    self.kept.push_front(item);
                    return false;
                }
            }
        }
        true
    }
}

/// One send's counters.
#[derive(Default)]
pub(crate) struct SendCounters {
    pub(crate) sent: AtomicU64,
    /// The loudest sample since the main thread last took it, as f32 bits.
    pub(crate) peak: AtomicU32,
    /// Packets sent without (all of) the card's audio, in all: while the
    /// card settles, or cut before the card's output was read.
    pub(crate) silent: AtomicU64,
    /// The media frame of the latest packet cut (on the real-time thread):
    /// how far a send that catches up may go ([`Engine::send_all`]).
    pub(crate) last_cut: AtomicI64,
    /// The media frame of the latest packet put off for the card's output
    /// ([`Engine::send_all`]), so each is counted once.
    pub(crate) put_off_at: AtomicI64,
    /// Its interface is away, and the packets not sent for that, in all
    /// ([`Sending::interface_away`]).
    pub(crate) away: AtomicBool,
    pub(crate) away_packets: AtomicU64,
}

/// What the real-time thread tells the main thread.
pub(crate) struct Shared {
    /// 0 no clock, 1 settling, 2 locked.
    pub(crate) line_state: AtomicU8,
    pub(crate) resyncs: AtomicU64,
    pub(crate) input_missing: AtomicU64,
    /// The least input lead, in frames, since the main thread last took it;
    /// i64::MAX when nothing was written.
    pub(crate) lead_min: AtomicI64,
    /// Passes that found the card's inputs already read past what was
    /// written (a stall of this thread, or the card's frame running ahead
    /// of its line), since the start: each begins again a packet past the
    /// card's frame, and is not in `lead_min`.
    pub(crate) input_behind: AtomicU64,
    /// The largest of those deficits (the card's frame less the next frame
    /// to write), in frames, since the start.
    pub(crate) input_deficit_most: AtomicU64,
    /// The longest time between two passes of the engine, in nanoseconds,
    /// since the main thread last took it; 0 before two passes.
    pub(crate) pass_gap_ns: AtomicI64,
    /// The same since the start.
    pub(crate) pass_gap_most_ns: AtomicI64,
    /// Passes whose output read stopped short of the card's output lag at
    /// the last frame the card had written, within its wait
    /// ([`CardIo::output_wait`]), since the start.
    pub(crate) output_short: AtomicU64,
    /// The most frames such a read stopped short, since the start.
    pub(crate) output_short_most: AtomicU64,
    /// Packets of a send put off for card output not read yet (within the
    /// card's wait), since the start: each once, however many passes it
    /// waited. The packets after it in the same wait leave late in its
    /// catch-up and are not counted.
    pub(crate) sends_put_off: AtomicU64,
    /// Waits for the card's output given up in local time, since the
    /// start: the read stopped short for longer than the wait takes at
    /// the card's rate (its frame not moving), and read on with silence.
    pub(crate) output_waits_given_up: AtomicU64,
    pub(crate) too_wide: AtomicU64,
    /// What the guard on the card's inputs changed: samples beyond full
    /// scale clamped, samples that were not numbers silenced.
    pub(crate) card_guard: GuardCounters,
    /// Set by the main thread before the engine runs: let samples beyond
    /// full scale through to the card ([`crate::BridgeConfig::card_headroom`]).
    pub(crate) card_headroom: AtomicBool,
    pub(crate) waiting_for_card: AtomicBool,
    /// The card's clock is not moving: on a plug-in without the idle ticker,
    /// no program is using it ([`CardHealth::idle`](crate::line::CardHealth::idle)).
    pub(crate) card_idle: AtomicBool,
    /// Something runs the card's cycles
    /// ([`CardHealth::driven`](crate::line::CardHealth::driven)).
    pub(crate) card_driven: AtomicBool,
    /// The card's cycles unfinished so far
    /// ([`CardHealth::unfinished`](crate::line::CardHealth::unfinished)).
    pub(crate) card_unfinished: AtomicU64,
    /// Each receive slot's loudest sample put on the card, as f32 bits.
    pub(crate) receive_peaks: Vec<AtomicU32>,
    /// Each send slot's counters.
    pub(crate) sends: Vec<SendCounters>,
    pub(crate) realtime_refused: AtomicBool,
    /// Set by the main thread: stop.
    pub(crate) stop: AtomicBool,
    /// Set by the main thread: park (stop using the card, keep everything
    /// else, and wait), for a host that makes its card again
    /// ([`CardHost::remake`](crate::CardHost::remake)). Cleared to go on.
    pub(crate) park: AtomicBool,
    /// Set by the real-time thread while it is parked: from then until
    /// `park` is cleared it calls nothing of the card.
    pub(crate) parked: AtomicBool,
    /// Why the real-time thread stopped by itself: 0 it did not, 1 busy,
    /// 2 resized, 3 failed, 4 too wide.
    pub(crate) stopped: AtomicU8,
    /// The pid of the program that took the card, plus one; 0 when the
    /// card did not know it.
    pub(crate) stopped_pid: AtomicU64,
    /// (inputs << 32 | outputs) of a card resized under the command, or
    /// attached again too wide.
    pub(crate) stopped_counts: AtomicU64,
    /// The most channels a side the engine handles, when the card was
    /// attached again with more.
    pub(crate) stopped_most: AtomicU64,
    /// (inputs << 32 | outputs): what the feeds and sends needed when the
    /// card was resized below it.
    pub(crate) stopped_needs: AtomicU64,
    /// Set by the main thread: the card inputs the feeds need (the highest
    /// a feed's map names, plus one). Read when the card is attached again.
    pub(crate) needs_inputs: AtomicU32,
    /// Set by the main thread: the card outputs the sends need.
    pub(crate) needs_outputs: AtomicU32,
    /// (inputs << 32 | outputs): the card's channels now.
    pub(crate) channels: AtomicU64,
    /// Times the card was attached again after it changed.
    pub(crate) reattaches: AtomicU64,
    /// The card's output lag ([`crate::line::CardIo::output_lag`]) as the
    /// real-time thread last read it: for the main thread's primes.
    pub(crate) output_lag: AtomicU32,
    /// Not the real-time thread's: how long the main thread waits for a
    /// resize to land, in nanoseconds (the bridge's `RESIZE_NS`; only a
    /// test that wants the time-out sets it shorter).
    pub(crate) resize_wait_ns: AtomicI64,
    /// Not the real-time thread's: how long a host's request whose answer
    /// never came waits for the main thread to end or to publish what
    /// stopped it, in nanoseconds (the bridge's `ASK_WAIT_NS`; only a test
    /// that wants the time-out sets it shorter).
    pub(crate) ask_wait_ns: AtomicI64,
}

impl Shared {
    pub(crate) fn new(capacity: Capacity) -> Shared {
        Shared {
            line_state: AtomicU8::new(0),
            resyncs: AtomicU64::new(0),
            input_missing: AtomicU64::new(0),
            lead_min: AtomicI64::new(i64::MAX),
            input_behind: AtomicU64::new(0),
            input_deficit_most: AtomicU64::new(0),
            pass_gap_ns: AtomicI64::new(0),
            pass_gap_most_ns: AtomicI64::new(0),
            output_short: AtomicU64::new(0),
            output_short_most: AtomicU64::new(0),
            sends_put_off: AtomicU64::new(0),
            output_waits_given_up: AtomicU64::new(0),
            too_wide: AtomicU64::new(0),
            card_guard: GuardCounters::new(),
            card_headroom: AtomicBool::new(false),
            waiting_for_card: AtomicBool::new(false),
            card_idle: AtomicBool::new(false),
            card_driven: AtomicBool::new(true),
            card_unfinished: AtomicU64::new(0),
            receive_peaks: (0..capacity.feeds).map(|_| AtomicU32::new(0)).collect(),
            sends: (0..capacity.sends)
                .map(|_| SendCounters::default())
                .collect(),
            realtime_refused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            park: AtomicBool::new(false),
            parked: AtomicBool::new(false),
            stopped: AtomicU8::new(0),
            stopped_pid: AtomicU64::new(0),
            stopped_counts: AtomicU64::new(0),
            stopped_needs: AtomicU64::new(0),
            stopped_most: AtomicU64::new(0),
            needs_inputs: AtomicU32::new(0),
            needs_outputs: AtomicU32::new(0),
            channels: AtomicU64::new(0),
            reattaches: AtomicU64::new(0),
            output_lag: AtomicU32::new(0),
            resize_wait_ns: AtomicI64::new(crate::bridge::RESIZE_NS),
            ask_wait_ns: AtomicI64::new(crate::bridge::ASK_WAIT_NS),
        }
    }

    /// Notes the card's (inputs, outputs).
    pub(crate) fn set_channels(&self, (inputs, outputs): (usize, usize)) {
        let packed = ((inputs as u64) << 32) | (outputs as u64 & 0xffff_ffff);
        self.channels.store(packed, Ordering::Relaxed);
    }

    /// The card's (inputs, outputs), as last noted.
    pub(crate) fn channels(&self) -> (usize, usize) {
        let packed = self.channels.load(Ordering::Relaxed);
        ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize)
    }

    /// Notes the card's (inputs, outputs) the feeds and sends need; the
    /// real-time thread stops if the card is attached again with fewer.
    pub(crate) fn set_needs(&self, (inputs, outputs): (u32, u32)) {
        self.needs_inputs.store(inputs, Ordering::Relaxed);
        self.needs_outputs.store(outputs, Ordering::Relaxed);
    }

    /// The card's (inputs, outputs) the feeds and sends need, as last noted.
    pub(crate) fn needs(&self) -> (u32, u32) {
        (
            self.needs_inputs.load(Ordering::Relaxed),
            self.needs_outputs.load(Ordering::Relaxed),
        )
    }

    /// Why the real-time thread stopped by itself, if it did.
    pub(crate) fn stopped(&self) -> Option<Stopped> {
        match self.stopped.load(Ordering::Acquire) {
            1 => {
                let pid = self.stopped_pid.load(Ordering::Relaxed);
                Some(Stopped::Busy {
                    pid: pid.checked_sub(1).map(|pid| pid as u32),
                })
            }
            2 => {
                let counts = self.stopped_counts.load(Ordering::Relaxed);
                let needs = self.stopped_needs.load(Ordering::Relaxed);
                Some(Stopped::Resized {
                    now: ((counts >> 32) as usize, (counts & 0xffff_ffff) as usize),
                    needs: ((needs >> 32) as u32, needs as u32),
                })
            }
            3 => Some(Stopped::Failed),
            4 => {
                let counts = self.stopped_counts.load(Ordering::Relaxed);
                Some(Stopped::TooWide {
                    now: ((counts >> 32) as usize, (counts & 0xffff_ffff) as usize),
                    most: self.stopped_most.load(Ordering::Relaxed) as usize,
                })
            }
            _ => None,
        }
    }

    pub(crate) fn note_stopped(&self, stopped: Stopped) {
        match stopped {
            Stopped::Busy { pid } => {
                let pid = pid.map_or(0, |pid| pid as u64 + 1);
                self.stopped_pid.store(pid, Ordering::Relaxed);
                self.stopped.store(1, Ordering::Release);
            }
            Stopped::Resized { now, needs } => {
                let counts = ((now.0 as u64) << 32) | now.1 as u64;
                self.stopped_counts.store(counts, Ordering::Relaxed);
                let needs = ((needs.0 as u64) << 32) | needs.1 as u64;
                self.stopped_needs.store(needs, Ordering::Relaxed);
                self.stopped.store(2, Ordering::Release);
            }
            Stopped::Failed => self.stopped.store(3, Ordering::Release),
            Stopped::TooWide { now, most } => {
                let counts = ((now.0 as u64) << 32) | now.1 as u64;
                self.stopped_counts.store(counts, Ordering::Relaxed);
                self.stopped_most.store(most as u64, Ordering::Relaxed);
                self.stopped.store(4, Ordering::Release);
            }
        }
    }
}

/// Raises an atomic peak (f32 bits; for samples' magnitudes, which are not
/// negative, the bits order as the values do).
fn raise_peak(peak: &AtomicU32, value: f32) {
    if value > 0.0 && value.is_finite() {
        peak.fetch_max(value.to_bits(), Ordering::Relaxed);
    }
}

pub(crate) fn take_peak(peak: &AtomicU32) -> f32 {
    f32::from_bits(peak.swap(0, Ordering::Relaxed))
}

/// Everything the real-time thread does to the card. Its memory is
/// allocated in [`Engine::new`]; after that nothing it does allocates, locks,
/// formats or prints. (The send sessions it drives are the library's: see
/// the module's comment.) `S` is a send (a type of the tests' own there).
pub(crate) struct Engine<C: CardIo, S = SendSlot> {
    card: C,
    line: Line,
    clock: Clock,
    /// The latest model the clock gave.
    held: Option<ClockModel>,
    /// The process's record of the machine's sleeps, as this engine has
    /// read it ([`anyway_stream::sleep`]): the one the library's sessions read.
    sleeps: SleepCursor,
    /// After the machine slept: the model a clock source gave last before
    /// the sleep, which is not taken again (it is behind by the sleep).
    stale: Option<ClockModel>,
    /// A sleep a test makes the next tick find.
    #[cfg(test)]
    slept_for_test: Option<i64>,
    capacity: Capacity,
    /// The feeds on the card, and the receive slot of each: at most one a
    /// slot, so never more than `capacity.feeds`.
    feeds: Vec<InputFeed>,
    feed_slots: Vec<usize>,
    /// The send in each send slot, `capacity.sends` of them.
    sends: Vec<Option<S>>,
    history: OutputHistory,
    /// The next card input frame to write: frames before it were written on
    /// this attachment, and are never written again.
    next_in: Option<u64>,
    /// The next card output frame to read.
    next_out: Option<u64>,
    /// The local time of the last pass ([`Engine::tick`]), for the gap
    /// between passes; none after a park, a reattach or a sleep.
    last_pass: Option<i64>,
    /// The last pass wrote the card's inputs (it was locked): a pass that
    /// then finds itself behind the card fell behind, not back from
    /// settling.
    wrote_inputs: bool,
    /// The card's input lead and output lag ([`CardIo::input_lead`],
    /// [`CardIo::output_lag`]), read when the engine is built, after the
    /// card is attached again, and in a pass that finds a new
    /// [`CardIo::timing_epoch`].
    input_lead: u32,
    output_lag: u32,
    /// The card's output wait ([`CardIo::output_wait`]), read with the lag.
    output_wait: u32,
    /// Frames the last output read stopped short of the lag, waiting for
    /// the card to write them (0: it read to the lag).
    out_short: u64,
    /// The local time the card's head was last seen to move while the
    /// reads stop short (or while a wait given up lasts): a head that
    /// stops is waited for no longer than the wait takes in time.
    out_short_since: Option<i64>,
    /// That wait was given up (counted once).
    out_gave_up: bool,
    /// The card's written head at the last short read: the time bound
    /// counts from when it last moved.
    out_written_last: Option<u64>,
    /// The card's timing epoch they were read at.
    timing_epoch: u32,
    /// The most channels a side of the card has: what the buffers below
    /// are sized for, and the most written or read.
    most_channels: usize,
    /// The send slot a pass begins at: 0, but for the pass after one in
    /// which a send held (then the slot after it; see [`Engine::send_all`]).
    first_send: usize,
    /// The rate and packet the card and its streams run at.
    format: CardFormat,
    block: Vec<f32>,
    scratch: Vec<f32>,
    out: Vec<f32>,
    shared: Arc<Shared>,
}

/// Its sends go before its card, also when the real-time thread unwinds:
/// a send is withdrawn while the card's real-time side is still held, as
/// on a stop ([`run_engine`]).
impl<C: CardIo, S> Drop for Engine<C, S> {
    fn drop(&mut self) {
        for send in &mut self.sends {
            drop(send.take());
        }
    }
}

impl<C: CardIo, S> Engine<C, S> {
    /// The engine of `card`, a side of which has at most `most_channels`
    /// channels (the card's [`CardHost::most_channels`](crate::CardHost::most_channels)):
    /// its buffers are sized for that many. A card with more on a side is
    /// refused here, at start ([`Stopped::TooWide`]), as it is when it is
    /// attached again that wide later: the engine never writes or reads
    /// narrower than the card.
    pub(crate) fn new(
        card: C,
        clock: Clock,
        capacity: Capacity,
        shared: Arc<Shared>,
        most_channels: usize,
    ) -> Result<Engine<C, S>, Stopped> {
        let (inputs, outputs) = card.channels();
        if inputs > most_channels || outputs > most_channels {
            return Err(Stopped::TooWide {
                now: (inputs, outputs),
                most: most_channels,
            });
        }
        let (input_lead, output_lag) = (card.input_lead(), card.output_lag());
        let output_wait = card.output_wait();
        let timing_epoch = card.timing_epoch();
        shared.output_lag.store(output_lag, Ordering::Relaxed);
        Ok(Engine {
            card,
            line: Line::new(),
            clock,
            held: None,
            sleeps: sleep::monitor().cursor(),
            stale: None,
            #[cfg(test)]
            slept_for_test: None,
            capacity,
            feeds: Vec::with_capacity(capacity.feeds),
            feed_slots: Vec::with_capacity(capacity.feeds),
            sends: (0..capacity.sends).map(|_| None).collect(),
            history: OutputHistory::new(most_channels),
            next_in: None,
            next_out: None,
            last_pass: None,
            wrote_inputs: false,
            input_lead,
            output_lag,
            output_wait,
            out_short: 0,
            out_short_since: None,
            out_gave_up: false,
            out_written_last: None,
            timing_epoch,
            most_channels,
            first_send: 0,
            format: CardFormat::DEFAULT,
            block: vec![0.0; MAX_BLOCK * most_channels],
            scratch: vec![0.0; MAX_BLOCK * most_channels],
            out: vec![0.0; MAX_BLOCK * most_channels],
            shared,
        })
    }

    /// The engine, run at `format` instead of 48 kHz in 1 ms packets: its
    /// line counts at the rate, and the sends' packets are cut at it.
    /// Before it runs (it sets the line afresh).
    pub(crate) fn at(mut self, format: CardFormat) -> Self {
        self.format = format;
        self.line = Line::at(format);
        self
    }

    /// The engine after its card moved to `format`'s rate, off the
    /// real-time thread (its thread stopped, the card asked for the rate,
    /// before a new thread runs it): a fresh line at the rate, the card's
    /// history and place cleared, its lead and lag read afresh. It keeps
    /// its clock, and its count of resyncs (a re-rate is not one). It
    /// has no feed: under match the card's rate is chosen before a feed
    /// is heard, so there is none to restore.
    pub(crate) fn rerated(mut self, format: CardFormat) -> Self {
        debug_assert!(
            self.feeds.is_empty(),
            "a feed ran before the card's rate was chosen"
        );
        self.feeds.clear();
        self.feed_slots.clear();
        self.history = OutputHistory::new(self.most_channels);
        self.wrote_inputs = false;
        self.last_pass = None;
        self.next_in = None;
        self.next_out = None;
        self.out_short = 0;
        self.out_short_since = None;
        self.out_gave_up = false;
        self.out_written_last = None;
        self.timing_epoch = self.card.timing_epoch();
        self.take_timing();
        let resyncs = self.line.resyncs();
        let mut engine = self.at(format);
        engine.line.carry_resyncs(resyncs);
        engine
    }

    /// A stretch longer than this (a second of the card's frames) is
    /// skipped, not caught up.
    fn skip_gap(&self) -> u64 {
        self.format.rate() as u64
    }

    /// Carries out one command from the main thread. It hands back at most
    /// the old clock and every feed on the card, or every send and their
    /// list: no more than a [`HandBack`] made for this capacity can keep.
    pub(crate) fn command(&mut self, command: ToEngine<S>, back: &mut HandBack<S>) {
        match command {
            ToEngine::Feed { slot, feed } => self.feed(slot, feed, back),
            ToEngine::Unfeed(slot) => self.unfeed(slot, back),
            ToEngine::Sends(new) => self.replace_sends(new, back),
            ToEngine::Send { slot, send } => match self.sends.get_mut(slot) {
                Some(place) => {
                    if let Some(old) = place.replace(send) {
                        back.give(Returned::Send {
                            slot,
                            send: old,
                            why: LetGo::Removed,
                        });
                    }
                    if let Some(counters) = self.shared.sends.get(slot) {
                        counters.sent.store(0, Ordering::Relaxed);
                        counters.silent.store(0, Ordering::Relaxed);
                        counters.away.store(false, Ordering::Relaxed);
                        counters.away_packets.store(0, Ordering::Relaxed);
                    }
                }
                None => back.give(Returned::Send {
                    slot,
                    send,
                    why: LetGo::Removed,
                }),
            },
            ToEngine::Unsend(slot) => {
                if let Some(old) = self.sends.get_mut(slot).and_then(Option::take) {
                    back.give(Returned::Send {
                        slot,
                        send: old,
                        why: LetGo::Removed,
                    });
                }
            }
            ToEngine::Clock(Clock::Held) => {
                // Keep running on the last model; let go of its source.
                self.stale = None;
                let old = std::mem::replace(&mut self.clock, Clock::Held);
                back.give(Returned::Clock(old));
            }
            ToEngine::Clock(clock) => {
                if self.held.is_some() || matches!(self.clock, Clock::Fixed(_)) {
                    // It ran on another clock: settle on this one.
                    self.line.unlock();
                }
                self.held = None;
                self.stale = None;
                let old = std::mem::replace(&mut self.clock, clock);
                back.give(Returned::Clock(old));
                while let Some(feed) = self.feeds.pop() {
                    self.feed_slots.pop();
                    back.give(Returned::Feed(feed));
                }
            }
        }
    }

    /// Puts `feed` on the card for receive `slot`. The inputs it names are
    /// taken from the other slots' feeds, in place: the later feed wins
    /// those inputs and no others. A feed that does not fit the card writes
    /// nothing, and takes no input from the others.
    fn feed(&mut self, slot: usize, feed: InputFeed, back: &mut HandBack<S>) {
        if slot >= self.capacity.feeds {
            back.give(Returned::Feed(feed));
            return;
        }
        if !feed.fits(self.card.channels().0) {
            self.place_feed(slot, feed, back);
            return;
        }
        // The inputs the new feed names, one bit each, on the stack.
        let mut taken = [0u64; (NO_INPUT as usize + 1) / 64];
        for &input in feed.map.iter().filter(|&&input| input != NO_INPUT) {
            taken[input as usize / 64] |= 1 << (input % 64);
        }
        for (other, _) in self
            .feeds
            .iter_mut()
            .zip(&self.feed_slots)
            .filter(|&(_, &other)| other != slot)
        {
            for input in other.map.iter_mut() {
                let named =
                    *input != NO_INPUT && (taken[*input as usize / 64] & (1 << (*input % 64))) != 0;
                if named {
                    *input = NO_INPUT;
                }
            }
        }
        self.place_feed(slot, feed, back);
    }

    /// Puts `feed` in receive `slot`, handing back the one it had.
    fn place_feed(&mut self, slot: usize, feed: InputFeed, back: &mut HandBack<S>) {
        match self.feed_slots.iter().position(|&s| s == slot) {
            Some(at) => {
                let old = std::mem::replace(&mut self.feeds[at], feed);
                back.give(Returned::Feed(old));
            }
            // One feed a slot: within the room allocated.
            None => {
                self.feeds.push(feed);
                self.feed_slots.push(slot);
            }
        }
    }

    /// The sends in `new` take slots `0..len` and every other slot is
    /// emptied. Each send let go of is handed back, in slot order, then
    /// `new`, holding any past the capacity: nothing grows.
    fn replace_sends(&mut self, mut new: Vec<S>, back: &mut HandBack<S>) {
        let take = new.len().min(self.sends.len());
        let mut incoming = new.drain(..take);
        for (slot, place) in self.sends.iter_mut().enumerate() {
            if let Some(old) = std::mem::replace(place, incoming.next()) {
                back.give(Returned::Send {
                    slot,
                    send: old,
                    why: LetGo::Superseded,
                });
            }
        }
        drop(incoming);
        for counters in &self.shared.sends {
            counters.sent.store(0, Ordering::Relaxed);
            counters.away.store(false, Ordering::Relaxed);
            counters.away_packets.store(0, Ordering::Relaxed);
        }
        back.give(Returned::Sends(new));
    }

    fn unfeed(&mut self, slot: usize, back: &mut HandBack<S>) {
        if let Some(at) = self.feed_slots.iter().position(|&s| s == slot) {
            self.feed_slots.swap_remove(at);
            let feed = self.feeds.swap_remove(at);
            back.give(Returned::Feed(feed));
        }
    }

    /// The model to follow now. A source's lost lock holds its last model,
    /// but not across a sleep of the machine (see [`Engine::resumed`]).
    fn model(&mut self) -> Option<ClockModel> {
        match &self.clock {
            Clock::None => None,
            Clock::Fixed(model) => Some(*model),
            Clock::Source(source) => {
                match source.try_clock() {
                    Some(Some(model)) if self.stale != Some(model) => {
                        self.held = Some(model);
                        self.stale = None;
                    }
                    // No time: any it gives from now on is from after the
                    // sleep.
                    Some(None) => self.stale = None,
                    _ => {}
                }
                self.held
            }
            Clock::Held => self.held,
        }
    }

    /// The machine slept for `slept_ns` (the library's local clock stopped
    /// meanwhile, and the network's time ran on), as the process's record
    /// of sleeps says: the model followed until then is behind by the
    /// sleep, so the line settles again. This machine's own clock
    /// ([`Clock::Fixed`]) moves on by the sleep, as a free-running send of
    /// the library's does (`SendSession::send_next`), so the sends opened
    /// on it are still cut from the card. A clock source's last model is
    /// dropped and not taken again: the card runs on its own, inputs
    /// silent, until the source gives a time after the sleep (a PTP
    /// service gives none from the pass that sees the sleep until it is
    /// locked again; a model it gives before that pass is the one from
    /// before the sleep, which is not taken). A model held for a clock that
    /// went away ([`Clock::Held`]) is dropped too.
    fn resumed(&mut self, slept_ns: i64) {
        match &mut self.clock {
            Clock::None => return,
            Clock::Fixed(model) => model.ptp_ref = model.ptp_ref.saturating_add(slept_ns),
            Clock::Source(_) => self.stale = self.held.take(),
            Clock::Held => self.held = None,
        }
        self.line.unlock();
    }

    /// A sleep of the machine the record of sleeps has and this engine has
    /// not acted on yet, if any: how long it slept.
    fn slept(&mut self) -> Option<i64> {
        #[cfg(test)]
        if let Some(slept) = self.slept_for_test.take() {
            return Some(slept);
        }
        self.sleeps.check()
    }

    /// The next tick finds that the machine slept `slept_ns`.
    #[cfg(test)]
    pub(crate) fn sleep_for_test(&mut self, slept_ns: i64) {
        self.slept_for_test = Some(slept_ns);
    }

    /// One pass at local time `now` (read just before): calls the card's
    /// own tick ([`CardIo::tick`]) first, whatever the clock, acts on a
    /// sleep of the machine if the record of sleeps has a new one
    /// ([`Engine::resumed`]: a few clock reads and atomic operations, no
    /// lock or allocation), then publishes
    /// the card's clock, writes its inputs (once locked) and reads its
    /// outputs.
    pub(crate) fn tick(&mut self, now: i64) -> Result<(), Stale> {
        self.card.tick(now.max(0) as u64);
        let epoch = self.card.timing_epoch();
        if epoch != self.timing_epoch {
            self.timing_epoch = epoch;
            self.take_timing();
        }
        let last = self.last_pass.replace(now);
        if let Some(slept) = self.slept() {
            self.resumed(slept);
        } else if let Some(last) = last {
            let gap = now - last;
            self.shared.pass_gap_ns.fetch_max(gap, Ordering::Relaxed);
            self.shared
                .pass_gap_most_ns
                .fetch_max(gap, Ordering::Relaxed);
        }
        let state = match self.model() {
            None => {
                // No clock: the card stays on this Mac's own clock, and the
                // claim on it stays alive.
                let frame = self.card.frame_at(now);
                if frame.is_finite() {
                    self.card.publish_line(now, frame, 1.0);
                }
                0
            }
            Some(model) => match self.line.tick(&self.card, &model, now) {
                LineState::Settling => 1,
                LineState::Locked => {
                    let wrote = self.write_inputs(now);
                    self.wrote_inputs = wrote.is_ok();
                    wrote?;
                    2
                }
            },
        };
        if state != 2 {
            self.wrote_inputs = false;
        }
        self.shared.line_state.store(state, Ordering::Relaxed);
        self.shared
            .resyncs
            .store(self.line.resyncs(), Ordering::Relaxed);
        self.read_outputs(now)
    }

    /// The card's whole frame at `now`, if it reads.
    fn present(&self, now: i64) -> Option<u64> {
        let frame = self.card.frame_at(now);
        (frame.is_finite() && frame >= 0.0).then_some(frame.floor() as u64)
    }

    fn write_inputs(&mut self, now: i64) -> Result<(), Stale> {
        let Some(present) = self.present(now) else {
            return Ok(());
        };
        let to = present + self.input_lead as u64;
        let mut from = self.next_in.unwrap_or(to);
        if from <= present || to.saturating_sub(from) > self.skip_gap() {
            // Fell behind the card (a stall, or settling): what is past
            // cannot be delivered. Begin again a packet past the present
            // frame, not a lead ahead: the card has not read the frames
            // after it yet, so what it reads unwritten is the deficit and
            // at most that packet, not the deficit and a whole lead.
            // Counted, with the deficit, when the pass before wrote too:
            // the least lead below cannot see these passes.
            if self.wrote_inputs && from <= present {
                self.shared.input_behind.fetch_add(1, Ordering::Relaxed);
                self.shared
                    .input_deficit_most
                    .fetch_max(present - from, Ordering::Relaxed);
            }
            let restart = (present + self.format.packet_frames() as u64).min(to);
            from = from.max(restart);
        } else {
            // How far ahead of the card the input still was when this pass
            // came: the margin the last pass left.
            self.shared
                .lead_min
                .fetch_min(from as i64 - present as i64, Ordering::Relaxed);
        }
        let inputs = self.card.channels().0;
        if inputs > self.most_channels {
            // Wider than the buffers, without having said Stale: taken as
            // Stale, so it is attached again (and stops the bridge if it
            // still is).
            return Err(Stale);
        }
        while from < to && inputs > 0 {
            let n = ((to - from) as usize).min(MAX_BLOCK);
            let block = &mut self.block[..n * inputs];
            let too_wide = assemble_inputs(
                &self.line,
                &mut self.feeds,
                inputs,
                from,
                n,
                block,
                &mut self.scratch,
                least_delay(self.input_lead, self.format),
                self.format.packet_frames(),
            );
            if too_wide > 0 {
                self.shared
                    .too_wide
                    .fetch_add(too_wide as u64, Ordering::Relaxed);
            }
            for (feed, &slot) in self.feeds.iter().zip(&self.feed_slots) {
                if let Some(peak) = self.shared.receive_peaks.get(slot) {
                    raise_peak(peak, feed.peak(block, inputs));
                }
            }
            // What reaches the card is within its full scale, and a
            // number (see anyway_stream::output_guard).
            let limit = if self.shared.card_headroom.load(Ordering::Relaxed) {
                OutputLimit::FLOAT_HEADROOM
            } else {
                OutputLimit::FLOAT
            };
            self.shared.card_guard.guard(block, limit);
            self.card.write_input(from, block)?;
            from += n as u64;
        }
        self.next_in = Some(from);
        Ok(())
    }

    fn read_outputs(&mut self, now: i64) -> Result<(), Stale> {
        let Some(present) = self.present(now) else {
            // Nothing read: no send waits on this pass's read.
            self.out_short = 0;
            self.out_short_since = None;
            self.out_gave_up = false;
            self.out_written_last = None;
            return Ok(());
        };
        let mut to = present.saturating_sub(self.output_lag as u64);
        let mut from = self.next_out.unwrap_or(to);
        if from > to || to - from > self.skip_gap() {
            from = to;
        }
        // A card that can be late writing its outputs: stop at its last
        // written frame, if that is within its wait, and read on from
        // there in a later pass. Further behind (a longer stall, or no
        // program playing) it is read as with no wait. A head that stops
        // moving is also waited for no longer than the wait takes in
        // local time (its frames at the card's rate, and a pass: for a card
        // whose frame stops too); past that the read goes on with silence,
        // counted, until the head moves or a read no longer stops.
        self.out_short = 0;
        let mut short_now = false;
        if self.output_wait > 0 {
            if let Some(written) = self.card.output_written() {
                let short = to.saturating_sub(written.max(from));
                if short > 0 && to - written <= self.output_wait as u64 {
                    short_now = true;
                    // The time bound is for a head that has stopped: it
                    // starts again each time the card writes on.
                    if self.out_written_last != Some(written) {
                        self.out_written_last = Some(written);
                        self.out_short_since = Some(now);
                        self.out_gave_up = false;
                    }
                    let since = *self.out_short_since.get_or_insert(now);
                    let wait_ns = i64::from(self.output_wait) * 1_000_000_000
                        / i64::from(self.format.rate())
                        + TICK_NS;
                    if now - since <= wait_ns {
                        to -= short;
                        self.out_short = short;
                        self.shared.output_short.fetch_add(1, Ordering::Relaxed);
                        self.shared
                            .output_short_most
                            .fetch_max(short, Ordering::Relaxed);
                    } else if !self.out_gave_up {
                        self.out_gave_up = true;
                        self.shared
                            .output_waits_given_up
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        if !short_now {
            self.out_short_since = None;
            self.out_gave_up = false;
            self.out_written_last = None;
        }
        let outputs = self.card.channels().1;
        if outputs > self.most_channels {
            // As in write_inputs.
            return Err(Stale);
        }
        while from < to && outputs > 0 {
            let n = ((to - from) as usize).min(MAX_BLOCK);
            let out = &mut self.out[..n * outputs];
            self.card.read_output(from, out)?;
            self.history.push(from, outputs, out);
            from += n as u64;
        }
        self.next_out = Some(from);
        Ok(())
    }

    /// After the card was attached again (off the real-time thread): settle
    /// again, write and read from the card's present, and take the card's
    /// lead and lag afresh.
    pub(crate) fn reattached(&mut self) {
        self.line.unlock();
        self.last_pass = None;
        self.wrote_inputs = false;
        self.next_in = None;
        self.next_out = None;
        self.timing_epoch = self.card.timing_epoch();
        self.take_timing();
    }

    /// Reads the card's lead and lag afresh. On a pass (a new timing
    /// epoch) nothing else changes: the line stays as it is, the input is
    /// written on from where it was, up to the new lead, and the output
    /// read from the new lag, back where a longer one puts it
    /// ([`CardIo::timing_epoch`]).
    fn take_timing(&mut self) {
        self.input_lead = self.card.input_lead();
        self.output_lag = self.card.output_lag();
        self.output_wait = self.card.output_wait();
        self.shared
            .output_lag
            .store(self.output_lag, Ordering::Relaxed);
    }

    /// What a send's packets are cut from: the card's output history.
    #[cfg(test)]
    fn cutter<'a>(&'a self, counters: &'a SendCounters) -> Cutter<'a> {
        Cutter {
            line: &self.line,
            history: &self.history,
            send_behind: send_behind(self.output_lag, self.format),
            counters,
        }
    }

    /// The source of one send's packets: the card outputs `outputs` names
    /// (from 0), in its order, from the card's output history.
    #[cfg(test)]
    pub(crate) fn cut<'a>(&'a self, outputs: &'a [u16], counters: &'a SendCounters) -> Cut<'a> {
        self.cutter(counters).cut(outputs)
    }
}

/// The card's output history as one send's packets are cut from it, with
/// that send's counters; [`Cutter::cut`] names the outputs.
pub(crate) struct Cutter<'a> {
    line: &'a Line,
    history: &'a OutputHistory,
    /// [`send_behind`] the card's output lag.
    send_behind: i64,
    counters: &'a SendCounters,
}

impl<'a> Cutter<'a> {
    /// The source of the packets of a send of the card outputs `outputs`
    /// names (from 0), in its order: allocates nothing.
    pub(crate) fn cut<'b>(&self, outputs: &'b [u16]) -> Cut<'b>
    where
        'a: 'b,
    {
        Cut {
            line: self.line,
            history: self.history,
            send_behind: self.send_behind,
            outputs,
            counters: self.counters,
        }
    }
}

/// Cuts a send's packets from the card's output history.
pub(crate) struct Cut<'a> {
    line: &'a Line,
    history: &'a OutputHistory,
    send_behind: i64,
    /// Stream channel k carries card output `outputs[k]`.
    outputs: &'a [u16],
    counters: &'a SendCounters,
}

impl PacketSource for Cut<'_> {
    /// The packet for media frame `frame` carries the card's output from
    /// [`send_behind`] the card's output lag frames before it, stamped with
    /// the frame it was taken at; silence while the card is settling.
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        self.counters.last_cut.store(frame, Ordering::Relaxed);
        let taken_at = frame - self.send_behind;
        match self.line.card_frame(taken_at) {
            Some(card_frame) if !self.outputs.is_empty() => {
                let frames = samples.len() / self.outputs.len();
                let real = self
                    .history
                    .take_each(card_frame, frames, self.outputs, samples);
                if real < frames {
                    self.counters.silent.fetch_add(1, Ordering::Relaxed);
                }
                let peak = samples.iter().fold(0f32, |p, s| p.max(s.abs()));
                raise_peak(&self.counters.peak, peak);
            }
            _ => {
                samples.fill(0.0);
                self.counters.silent.fetch_add(1, Ordering::Relaxed);
            }
        }
        taken_at
    }
}

/// The most packets a send a whole packet or more behind sends in one pass
/// beyond its own: it catches up a few at a time, each one already due and
/// within the output the last tick read. Four: a send handed over up to
/// four passes late is back on time in the first pass, the burst is at most
/// five packets (5 ms of audio, every one already due), and the pass's own
/// cost stays a few sends' worth.
pub(crate) const MOST_CATCH_UP: usize = 4;

/// Whether the card's output history (read up to card frame `next_out`,
/// exclusive, by the last tick) holds the whole packet of `packet` frames
/// from media frame `frame`, whose output was taken `send_behind` frames
/// before it.
fn history_holds(
    line: &Line,
    next_out: Option<u64>,
    frame: i64,
    send_behind: i64,
    packet: i64,
) -> bool {
    match (line.card_frame(frame - send_behind), next_out) {
        (Some(card), Some(end)) => card + packet <= end as i64,
        _ => false,
    }
}

/// Whether a send's next packet, from media frame `frame`, waits for card
/// output not read yet: it needs frames past `next_out` (where the reads
/// stand), but no more than `wait` past it.
fn waits_for_output(
    line: &Line,
    next_out: Option<u64>,
    frame: i64,
    send_behind: i64,
    packet: i64,
    wait: u32,
) -> bool {
    match (line.card_frame(frame - send_behind), next_out) {
        (Some(card), Some(end)) => {
            let need = card + packet - end as i64;
            need > 0 && need <= wait as i64
        }
        _ => false,
    }
}

/// How long a pass in which every send was put off for the card's output
/// waits before the next: the card writes in ticks of its own, so a
/// fraction of a pass.
const PUT_OFF_NS: i64 = TICK_NS / 4;

/// What one call of [`Sending::send_next`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SendProgress {
    /// How many packets the send has sent.
    pub(crate) sent: u64,
    /// How long after it was due the packet left (0 for none sent).
    pub(crate) late_ns: i64,
}

/// A send as the real-time loop drives it.
pub(crate) trait Sending {
    /// Sends its next packet once it is due, cut by `cutter` from the card
    /// outputs it names ([`Cutter::cut`]; the first send of a pass waits
    /// for its packet's time); gives how many it has sent, and how late
    /// that packet left.
    fn send_next(&mut self, cutter: &Cutter<'_>) -> SendProgress;
    /// How many of its calls held so far: sent nothing and waited a
    /// packet's time (the library's `SendSession::held`, after a sleep of
    /// the machine). By default none.
    fn held(&self) -> u64 {
        0
    }
    /// Whether its interface is away now (its packets fail as the network
    /// gone, two or more in a row; it goes on pacing and trying, and is
    /// back at the first packet that leaves), and how many packets were
    /// not sent for that so far: the library's
    /// `SendSession::interface_away` and `away_packets`. By default
    /// neither.
    fn interface_away(&self) -> (bool, u64) {
        (false, 0)
    }
}

impl<C: CardIo, S: Sending> Engine<C, S> {
    /// Whether any slot holds a send.
    pub(crate) fn sending(&self) -> bool {
        self.sends.iter().any(Option::is_some)
    }

    /// Drives each slot's send once, in slot order. A send whose packet
    /// left a whole packet late or more (one handed over a pass or more
    /// after its prime, behind a running send that paced the pass) sends
    /// its next ones in the same pass, as they are already due and so
    /// wait for nothing, up to [`MOST_CATCH_UP`] more, and only as far as
    /// the card's output history holds (what the last tick read): it is
    /// back on the running sends' packet times within a pass or two, never
    /// sends a packet before its time, and a loop that ran late as a whole
    /// (a stall, when even the history is behind) sends one packet a send
    /// a pass as before, never silence it would not have sent.
    ///
    /// **A send that holds** (timed by PTP after a sleep of the machine,
    /// until the service is locked again: [`Sending::held`]) waits a
    /// packet's time in its call and sends nothing. So that a pass costs
    /// one such wait, not one a send (256 sends: 256 ms a pass, for as
    /// long as no master is back), the pass ends its sends at the first
    /// call that held: the sends after it are not called in that pass, and
    /// the next pass begins at the slot after it. While every send holds,
    /// each pass makes one call, whose wait paces it a packet's time as a
    /// send's own wait does, and the sends are asked in turn; once the
    /// clock is back, the send asked is timed afresh at once (the library's
    /// re-anchor, which waits for nothing), the sends after it in that pass
    /// too, and the pass after begins at slot 0 again. A send that does
    /// not hold, behind one that does in a pass (only a send on another
    /// clock: the bridge's sends share one), is called a pass later, and
    /// catches up as above.
    ///
    /// **A send put off for the card's output** (a card that can be late
    /// writing it: [`CardIo::output_wait`]): while the last read stopped
    /// short of the lag, a send whose next packet needs frames it has not
    /// read is not called in that pass; it goes on, late and with the
    /// audio, once they are read (catching up as above). Gives whether any
    /// send was called: a pass that called none is paced by the caller.
    pub(crate) fn send_all(&mut self) -> bool {
        let count = self.sends.len();
        let start = self.first_send % count.max(1);
        let mut held = None;
        let mut called = false;
        let behind = send_behind(self.output_lag, self.format);
        let packet = self.format.packet_frames() as i64;
        for k in 0..count {
            let slot = (start + k) % count;
            let (Some(send), counters) = (&mut self.sends[slot], &self.shared.sends[slot]) else {
                continue;
            };
            let next = counters.last_cut.load(Ordering::Relaxed) + packet;
            if self.out_short > 0
                && waits_for_output(
                    &self.line,
                    self.next_out,
                    next,
                    behind,
                    packet,
                    self.output_wait,
                )
            {
                if counters.put_off_at.swap(next, Ordering::Relaxed) != next {
                    self.shared.sends_put_off.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            called = true;
            let held_before = send.held();
            let cutter = Cutter {
                line: &self.line,
                history: &self.history,
                send_behind: send_behind(self.output_lag, self.format),
                counters,
            };
            let mut progress = send.send_next(&cutter);
            if send.held() != held_before {
                held = Some(slot);
                counters.sent.store(progress.sent, Ordering::Relaxed);
                show_away(send, counters);
                break;
            }
            let mut more = 0;
            let next = || counters.last_cut.load(Ordering::Relaxed) + packet;
            while progress.late_ns >= self.format.packet_ns()
                && more < MOST_CATCH_UP
                && history_holds(&self.line, self.next_out, next(), behind, packet)
            {
                progress = send.send_next(&cutter);
                more += 1;
            }
            counters.sent.store(progress.sent, Ordering::Relaxed);
            show_away(send, counters);
        }
        self.first_send = held.map_or(0, |slot| slot + 1);
        called
    }
}

/// Shows whether a send's interface is away, and its packets not sent for
/// that, to the main thread.
fn show_away(send: &impl Sending, counters: &SendCounters) {
    let (away, packets) = send.interface_away();
    counters.away.store(away, Ordering::Relaxed);
    counters.away_packets.store(packets, Ordering::Relaxed);
}

impl Sending for SendSlot {
    fn send_next(&mut self, cutter: &Cutter<'_>) -> SendProgress {
        let sent = self.session.send_next(&mut cutter.cut(&self.outputs));
        SendProgress {
            sent: self.session.sent(),
            late_ns: sent.late_ns,
        }
    }

    fn held(&self) -> u64 {
        self.session.held()
    }

    fn interface_away(&self) -> (bool, u64) {
        (self.session.interface_away(), self.session.away_packets())
    }
}

/// One send on the real-time thread.
pub(crate) struct SendSlot {
    session: SendSession,
    /// Stream channel k carries card output `outputs[k]` (from 0).
    /// Allocated on the main thread; the slot goes back there to be
    /// dropped when the send is removed or superseded.
    outputs: Box<[u16]>,
}

impl SendSlot {
    /// `session`, sending the card's outputs `outputs` names (from 0), in
    /// its order; as many as the session has channels.
    pub(crate) fn new(session: SendSession, outputs: Box<[u16]>) -> SendSlot {
        SendSlot { session, outputs }
    }
}

/// Puts the calling thread back on the ordinary policy, for work that may
/// block or allocate: Linux's `SCHED_OTHER`, which takes priority 0.
#[cfg(target_os = "linux")]
fn leave_real_time() {
    let param = libc::sched_param { sched_priority: 0 };
    // SAFETY: sets the scheduling class of the calling thread only.
    unsafe {
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_OTHER, &param);
    }
}

/// Elsewhere the thread was never raised ([`enter_real_time`] is refused):
/// nothing to do.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn leave_real_time() {}

/// Raises the calling thread to real-time scheduling for a period of 1 ms
/// and 0.3 ms of work, through the library's
/// [`promote_current_thread`](anyway_stream::realtime::promote_current_thread),
/// which has a body per system: Mach's time-constraint policy on macOS,
/// `SCHED_FIFO` on Linux (with `CAP_SYS_NICE` or an rtprio limit), and a
/// refusal elsewhere. A refusal is noted in [`Shared::realtime_refused`],
/// and the thread runs on, unraised.
fn enter_real_time(shared: &Shared) {
    if !anyway_stream::realtime::promote_current_thread(1_000_000, 300_000) {
        shared.realtime_refused.store(true, Ordering::Relaxed);
    }
}

/// The time the real-time loop is paced by: the host's clock, or a test's.
pub(crate) trait Pace {
    /// Local nanoseconds now.
    fn now(&self) -> i64;
    /// Waits until local time `at` (not at all once it has passed).
    fn sleep_until(&self, at: i64);
}

/// The host's clock.
struct HostTime;

impl Pace for HostTime {
    fn now(&self) -> i64 {
        local_now_ns()
    }

    fn sleep_until(&self, at: i64) {
        net::sleep_until(at);
    }
}

/// One pass of the real-time loop, then the engine's tick. With no send it
/// waits for the next millisecond of its own (`next_tick`). With sends, each
/// sends what is due: the first waits for its packet's time, and the rest
/// are due by then, since every send reaches the engine primed (see
/// [`Prime`]): a send whose first packet were
/// timed here would hold the pass until the end of the packet after the
/// next, three milliseconds after the last tick, past the card's input lead.
/// A send taken a pass or more after its prime starts that many packets
/// behind; it catches up without waiting ([`Engine::send_all`]).
pub(crate) fn pace_and_tick<C: CardIo, S: Sending>(
    engine: &mut Engine<C, S>,
    time: &impl Pace,
    next_tick: &mut i64,
) -> Result<(), Stale> {
    if !engine.sending() {
        time.sleep_until(*next_tick);
        *next_tick += TICK_NS;
        let now = time.now();
        if now - *next_tick > 10 * TICK_NS {
            *next_tick = now + TICK_NS;
        }
    } else if !engine.send_all() {
        time.sleep_until(time.now() + PUT_OFF_NS);
    }
    engine.tick(time.now())
}

/// The real-time thread: runs the engine each millisecond until told to
/// stop or the card is lost. `sends` take the first send slots before it
/// starts. Sends are dropped here, after it leaves real-time scheduling, so
/// their announcements are withdrawn; the engine, holding the card and the
/// feeds, is handed back to be dropped by the caller.
///
/// The channel ends (`commands`, and the hand-back with what it kept) are
/// let go here, after [`run_engine_on`], off real-time scheduling: closing
/// a channel locks its wakers' mutex, which std's pthread mutex (macOS,
/// the BSDs) allocates on its first lock.
pub(crate) fn run_engine<C: CardIo + Reattach, S: Sending>(
    engine: Engine<C, S>,
    sends: Vec<S>,
    commands: Receiver<ToEngine<S>>,
    mut back: HandBack<S>,
) -> Engine<C, S> {
    run_engine_on(engine, sends, &commands, &mut back, &HostTime)
}

/// [`run_engine`], paced by `time` (the host's clock, or a test's).
/// Each pass it shows the card's channels and health ([`CardIo::health`])
/// in [`Shared`]. The channel ends are only borrowed: the caller lets
/// them go (see [`run_engine`]).
fn run_engine_on<C: CardIo + Reattach, S: Sending>(
    mut engine: Engine<C, S>,
    sends: Vec<S>,
    commands: &Receiver<ToEngine<S>>,
    back: &mut HandBack<S>,
    time: &impl Pace,
) -> Engine<C, S> {
    #[cfg(any(test, feature = "test-support"))]
    crate::for_tests::real_time_thread_began();
    let shared = engine.shared.clone();
    engine.command(ToEngine::Sends(sends), back);
    enter_real_time(&shared);
    let mut next_tick = time.now() + TICK_NS;
    while !shared.stop.load(Ordering::Relaxed) {
        if park_while_asked(&shared, &engine.card, time) {
            engine.last_pass = None;
        }
        take_commands(&mut engine, commands, back);
        if pace_and_tick(&mut engine, time, &mut next_tick).is_err() {
            if let Some(stopped) = reattach(&mut engine, &shared) {
                shared.note_stopped(stopped);
                break;
            }
        }
        let health = engine.card.health();
        shared
            .input_missing
            .store(health.input_missing, Ordering::Relaxed);
        shared.set_channels(engine.card.channels());
        shared.card_idle.store(health.idle, Ordering::Relaxed);
        shared.card_driven.store(health.driven, Ordering::Relaxed);
        shared
            .card_unfinished
            .store(health.unfinished, Ordering::Relaxed);
    }
    engine.card.off_card();
    leave_real_time();
    for send in &mut engine.sends {
        drop(send.take());
    }
    engine
}

/// While the main thread asks it to park ([`Shared::park`]): says so
/// ([`Shared::parked`]) and waits, calling nothing of the card, a
/// millisecond at a time, until it is let go or told to stop. Its sends
/// and feeds stay as they are: to them the park is a stall of the
/// machine, which the passes already ride out (a send catches up on its
/// packet times, the card's line takes up from its own frames).
fn park_while_asked(shared: &Shared, card: &impl CardIo, time: &impl Pace) -> bool {
    if !shared.park.load(Ordering::SeqCst) {
        return false;
    }
    card.off_card();
    shared.parked.store(true, Ordering::SeqCst);
    while shared.park.load(Ordering::SeqCst) && !shared.stop.load(Ordering::Relaxed) {
        time.sleep_until(time.now() + TICK_NS);
    }
    shared.parked.store(false, Ordering::SeqCst);
    true
}

/// Carries out the main thread's commands, as long as everything handed
/// back has gone (see [`HandBack`]). New sends count their packets from 0.
fn take_commands<C: CardIo, S>(
    engine: &mut Engine<C, S>,
    commands: &Receiver<ToEngine<S>>,
    back: &mut HandBack<S>,
) {
    while back.ready() {
        let Ok(command) = commands.try_recv() else {
            return;
        };
        engine.command(command, back);
    }
}

/// The card changed under the command: attach again, off real-time
/// scheduling. Gives why the command must stop, if it must.
fn reattach<C: CardIo + Reattach, S>(
    engine: &mut Engine<C, S>,
    shared: &Shared,
) -> Option<Stopped> {
    engine.card.off_card();
    leave_real_time();
    let stopped = reattach_card(engine, shared);
    if stopped.is_none() {
        enter_real_time(shared);
    }
    stopped
}

/// Attaches the card again until it is (and carries on if it holds what
/// the feeds and sends need now, [`Shared::needs`]), or must stop.
fn reattach_card<C: CardIo + Reattach, S>(
    engine: &mut Engine<C, S>,
    shared: &Shared,
) -> Option<Stopped> {
    shared.waiting_for_card.store(true, Ordering::Relaxed);
    let stopped = loop {
        let reattached = engine.card.reattach();
        match after_reattach(reattached, shared.needs(), engine.most_channels) {
            AfterStale::CarryOn => {
                engine.reattached();
                shared.reattaches.fetch_add(1, Ordering::Relaxed);
                break None;
            }
            AfterStale::Stop(stopped) => break Some(stopped),
            AfterStale::TryAgain if shared.stop.load(Ordering::Relaxed) => break None,
            AfterStale::TryAgain => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    shared.waiting_for_card.store(false, Ordering::Relaxed);
    stopped
}

/// A receive session on the host's network, and whether the interface it
/// comes in on is away. The library joins the stream's group again by
/// itself when the interface is back, retrying a join that fails (macOS
/// gives "Can't assign requested address" until the address is back) once
/// a second; it tells that as events ([`ReceiveEvent::InterfaceGone`],
/// [`ReceiveEvent::InterfaceBack`]), but an event can be missed (its log
/// keeps the last 256), so "away" is taken from the interface's state now
/// ([`anyway_stream::link::interface_present`]), and the events only say that
/// it went away during this session.
pub(crate) struct HostReceive {
    session: ReceiveSession,
    /// The interface it comes in on.
    interface: Ipv4Addr,
    /// Where its events were read up to.
    cursor: u64,
    away: AwayWatch,
}

impl HostReceive {
    pub(crate) fn new(session: ReceiveSession, interface: Ipv4Addr) -> HostReceive {
        HostReceive {
            session,
            interface,
            cursor: 0,
            away: AwayWatch::default(),
        }
    }
}

/// A receive with a packet this recent is not away: the interface is not
/// looked at (a system call) while packets come.
const HEARD_RECENTLY_NS: i64 = 1_000_000_000;

/// Whether a receive session's interface is away. Pure.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AwayWatch {
    /// It went away during this session (its `InterfaceGone` was read).
    went_away: bool,
}

impl AwayWatch {
    pub(crate) fn note(&mut self, event: &ReceiveEvent) {
        if let ReceiveEvent::InterfaceGone = event {
            self.went_away = true;
        }
    }

    /// Away while the interface's address is not the machine's
    /// (`present`, as it is now); and, once it went away during this
    /// session, while the session is `failing` (joining the group again
    /// fails; the library tries again each second). A failing read with
    /// no interface gone is not the interface away. Not bounded here: the
    /// main thread drops a session held away too long
    /// ([`AWAY_MOST_NS`](crate::main_thread::AWAY_MOST_NS)).
    pub(crate) fn away(&self, present: bool, failing: bool) -> bool {
        !present || (self.went_away && failing)
    }
}

impl Session for HostReceive {
    fn timing_is_ptp(&self) -> bool {
        matches!(self.session.timing(), Timing::Ptp)
    }

    fn stats(&self) -> ReceiverStats {
        self.session.stats()
    }

    fn late_kept(&self) -> u64 {
        self.session.counts().late
    }

    fn last_packet_ns(&self) -> Option<i64> {
        self.session.last_packet_ns()
    }

    fn stopped(&self) -> bool {
        self.session.health() == Health::Stopped
    }

    fn settled(&self) -> bool {
        self.session.settled()
    }

    /// As [`AwayWatch`] says, from its events, its health and the
    /// interface now; never while its packets come.
    fn interface_away(&mut self) -> bool {
        for event in self.session.events(&mut self.cursor) {
            self.away.note(&event);
        }
        let heard = self.session.last_packet_ns();
        if heard.is_some_and(|ns| local_now_ns() - ns < HEARD_RECENTLY_NS) {
            return false;
        }
        let present = anyway_stream::link::interface_present(self.interface);
        let failing = matches!(self.session.health(), Health::Failing { .. });
        self.away.away(present, failing)
    }

    fn clock(&self) -> Arc<dyn ClockSource> {
        self.session.clock()
    }

    /// Its width is the stream's, which equals the map's (checked before
    /// it started).
    fn feed(&self, map: &[u16]) -> InputFeed {
        InputFeed::new(
            map.into(),
            self.session.reader(),
            self.session.media(),
            // Never read nearer than the card's least delay: the engine
            // sees to that ([`least_delay`]).
            self.session.read_behind_frames(),
        )
    }
}

impl Prime for SendSlot {
    /// Its first packet, silent, sent from the main thread (see [`Prime`]),
    /// stamped as the real-time thread stamps the packets after it.
    fn prime(&mut self, send_behind: i64) {
        self.session.send_next(&mut Silence { send_behind });
    }
}

/// A packet of silence, stamped as [`Cut`] stamps a packet: `send_behind`
/// frames before its frame.
struct Silence {
    send_behind: i64,
}

impl anyway_stream::send_session::PacketSource for Silence {
    fn fill(
        &mut self,
        frame: i64,
        _: &ClockModel,
        _: &anyway_stream::clock::MediaClock,
        samples: &mut [f32],
    ) -> i64 {
        samples.fill(0.0);
        frame - self.send_behind
    }
}

impl Superseded for SendSlot {
    fn leave_announced(&mut self) {
        self.session.leave_announced();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::{CardHealth, Reattached};
    use anyway_stream::ring::{ring, RingWriter};
    use anyway_stream::send_session::FRAMES_PER_PACKET;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::mpsc::sync_channel;

    /// A card that asks for no memory: it follows the published line at
    /// its rate, counts what it is written and plays silence.
    struct QuietCard {
        /// Frames a nanosecond.
        per_ns: Cell<f64>,
        line: Cell<Option<(i64, f64, f64)>>,
        written: Cell<u64>,
    }

    impl QuietCard {
        fn at(rate: u32) -> QuietCard {
            QuietCard {
                per_ns: Cell::new(rate as f64 * 1e-9),
                line: Cell::new(None),
                written: Cell::new(0),
            }
        }
    }

    impl Reattach for QuietCard {
        fn reattach(&mut self) -> Reattached {
            Reattached::Counts(2, 2)
        }
    }

    impl CardIo for QuietCard {
        fn channels(&self) -> (usize, usize) {
            (2, 2)
        }
        fn input_lead(&self) -> u32 {
            (self.per_ns.get() * 3e6) as u32
        }
        fn output_lag(&self) -> u32 {
            (self.per_ns.get() * 1e6) as u32
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            match self.line.get() {
                Some((at, frame, ratio)) => {
                    frame + (local_ns - at) as f64 * self.per_ns.get() * ratio
                }
                None => 2_000_000.0 + (local_ns - START) as f64 * self.per_ns.get(),
            }
        }
        fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
            self.line.set(Some((local_ns, frame, ratio)));
        }
        fn write_input(&self, _: u64, samples: &[f32]) -> Result<(), Stale> {
            self.written
                .set(self.written.get() + samples.len() as u64 / 2);
            Ok(())
        }
        fn read_output(&self, _: u64, out: &mut [f32]) -> Result<usize, Stale> {
            out.fill(0.0);
            Ok(out.len() / 2)
        }
    }

    /// T8: the real-time thread allocates and frees nothing, before a
    /// re-rate or after it, through the thread swap the bridge makes: a
    /// thread runs the engine at 48 kHz until stopped; the engine comes
    /// back, is rebuilt at 96 kHz ([`Engine::rerated`], the main thread's
    /// work, not counted) and runs on a new thread, told its PTP clock
    /// again as [`Main::rerated`](crate::main_thread::Main::rerated) tells
    /// it; then once more at 192 kHz, with a feed. Each thread's whole run
    /// ([`run_engine_on`]: its commands, every pass and tick, its stop) is
    /// counted; the making of each feed and queue is not, nor the letting
    /// go of the channel ends and the hand-back after it, off real-time
    /// scheduling (as [`run_engine`] does): closing a channel allocates on
    /// macOS (std's pthread mutex is made on its first lock).
    #[test]
    fn the_engine_allocates_nothing_before_or_after_a_re_rate() {
        struct Ptp(ClockModel);
        impl ClockSource for Ptp {
            fn clock(&self) -> Option<ClockModel> {
                Some(self.0)
            }
            fn try_clock(&self) -> Option<Option<ClockModel>> {
                Some(Some(self.0))
            }
        }

        // The count itself counts.
        let (_, allocated, freed) =
            crate::alloc_count::counted(|| drop(Vec::<u8>::with_capacity(8)));
        assert_eq!((allocated, freed), (1, 1));

        let capacity = Capacity { feeds: 1, sends: 0 };
        let shared = Arc::new(Shared::new(capacity));
        let model = model(0.0);
        let ptp: Arc<dyn ClockSource> = Arc::new(Ptp(model));
        let mut engine: Engine<QuietCard, SendSlot> = Engine::new(
            QuietCard::at(48_000),
            Clock::Fixed(model),
            capacity,
            shared.clone(),
            8,
        )
        .unwrap()
        .at(CardFormat::DEFAULT);
        let mut clock = START;
        for (rate, fed) in [(48_000, false), (96_000, false), (192_000, true)] {
            if rate != 48_000 {
                // The main thread's work, the real-time thread stopped.
                shared.stop.store(false, Ordering::Relaxed);
                engine.card.per_ns.set(rate as f64 * 1e-9);
                engine = engine.rerated(CardFormat::new(rate, 1000).unwrap());
            }
            let (to_engine, commands) = sync_channel(4);
            let (back, returned) = sync_channel(16);
            let back = HandBack::new(back, capacity);
            if rate != 48_000 {
                to_engine
                    .send(ToEngine::Clock(Clock::Source(ptp.clone())))
                    .unwrap();
            }
            // Kept here: a feed's ring is made, and let go, off that thread.
            let mut writer = None;
            if fed {
                let media = MediaClock {
                    sample_rate: rate,
                    offset: 0,
                };
                let (ring_writer, reader) = ring(2, 4 * rate as usize / 100);
                writer = Some(ring_writer);
                let feed = InputFeed::span(0, 2, reader, media, rate / 100);
                to_engine.send(ToEngine::Feed { slot: 0, feed }).unwrap();
            }
            let written = engine.card.written.get();
            let thread_shared = shared.clone();
            let real_time = std::thread::spawn(move || {
                let time = StopAfter {
                    clock: Cell::new(clock),
                    waits: Cell::new(0),
                    passes: 3_000,
                    shared: thread_shared,
                };
                let mut back = back;
                let (engine, allocated, freed) = crate::alloc_count::counted(|| {
                    run_engine_on(engine, Vec::new(), &commands, &mut back, &time)
                });
                // Let go here, uncounted, as `run_engine` does.
                drop((commands, back));
                (engine, allocated, freed, time.clock.get())
            });
            let (back_engine, allocated, freed, now) = real_time.join().unwrap();
            engine = back_engine;
            clock = now;
            assert_eq!(
                shared.line_state.load(Ordering::Relaxed),
                2,
                "{rate} Hz: the line locked"
            );
            assert_eq!(engine.format.rate(), rate);
            assert_eq!(
                matches!(engine.clock, Clock::Source(_)),
                rate != 48_000,
                "{rate} Hz: the PTP clock told again was taken"
            );
            if fed {
                let frames = engine.card.written.get() - written;
                assert!(
                    frames > rate as u64 / 2,
                    "{rate} Hz: {frames} frames written"
                );
            }
            assert_eq!((allocated, freed), (0, 0), "{rate} Hz: allocations, frees");
            // What the thread handed back (the clock it let go) goes here.
            drop(returned);
            drop(writer);
            drop(to_engine);
            if fed {
                // Taken off before the next move, as the main thread
                // would never move a card with a feed on it.
                engine.feeds.clear();
                engine.feed_slots.clear();
            }
        }
    }

    /// The engine's run closes no channel: its ends are let go after it
    /// (by [`run_engine`]), off the count. Here the main thread has let go
    /// of its own ends first, so the thread's are the last: had the run let
    /// go of them, it would close both channels and free them, which counts
    /// on every system. (Closing a channel the other side still holds
    /// counts only on macOS and the BSDs, where std's mutex is made on its
    /// first lock: the test above, which failed on a Mac only.)
    #[test]
    fn the_engine_closes_no_channel_while_it_runs() {
        let capacity = Capacity { feeds: 1, sends: 0 };
        let shared = Arc::new(Shared::new(capacity));
        let engine: Engine<QuietCard, SendSlot> = Engine::new(
            QuietCard::at(48_000),
            Clock::Fixed(model(0.0)),
            capacity,
            shared.clone(),
            8,
        )
        .unwrap()
        .at(CardFormat::DEFAULT);
        let (to_engine, commands) = sync_channel::<ToEngine<SendSlot>>(4);
        let (back, returned) = sync_channel(16);
        let back = HandBack::new(back, capacity);
        drop((to_engine, returned));
        let real_time = std::thread::spawn(move || {
            let time = StopAfter {
                clock: Cell::new(START),
                waits: Cell::new(0),
                passes: 100,
                shared,
            };
            let mut back = back;
            let (engine, allocated, freed) = crate::alloc_count::counted(|| {
                run_engine_on(engine, Vec::new(), &commands, &mut back, &time)
            });
            drop((commands, back, engine));
            (allocated, freed)
        });
        assert_eq!(real_time.join().unwrap(), (0, 0), "allocations, frees");
    }

    #[test]
    fn a_receive_is_away_while_its_address_is_gone_or_its_join_again_fails() {
        let mut watch = AwayWatch::default();
        // The address gone now: away, whatever the events said (one may
        // have been pushed out of the log).
        assert!(watch.away(false, false));
        // Present, never gone: a failing read is not the interface away.
        assert!(!watch.away(true, false));
        assert!(!watch.away(true, true));
        watch.note(&ReceiveEvent::NoFreshDescription);
        assert!(!watch.away(true, true));
        watch.note(&ReceiveEvent::InterfaceGone);
        assert!(watch.away(false, false));
        // Present again, but joining the group again fails ("Can't assign
        // requested address" a moment after the address is back): away.
        assert!(watch.away(true, true));
        // Joined (its InterfaceBack missed or not): back.
        assert!(!watch.away(true, false));
    }

    const PTP_NOW: i64 = 1_797_000_000_000_000_000;
    const START: i64 = 6_000_000_000;
    const MS: i64 = 1_000_000;
    /// A packet's time at the default format (1 ms).
    const PACKET_NS: i64 = 1_000_000;
    const MEDIA: MediaClock = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };

    /// A card that follows the published line at once and exactly; before
    /// one it runs at 48 kHz on the local clock.
    struct FakeCard {
        state: RefCell<Fake>,
    }

    struct Fake {
        line: Option<(i64, f64, f64)>,
        channels: (usize, usize),
        /// Resized: the counts it is attached again with; until then
        /// every write and read is stale.
        resized: Option<(usize, usize)>,
        /// Every input write: (first frame, samples).
        writes: Vec<(u64, Vec<f32>)>,
        /// Every output read: (first frame, frames).
        reads: Vec<(u64, usize)>,
        /// (input lead, output lag).
        delays: (u32, u32),
        /// The (input lead, output lag) it is attached again with, if they
        /// change then.
        delays_after: Option<(u32, u32)>,
        /// Its frames per local nanosecond: 48 kHz unless a test sets
        /// another rate ([`FakeCard::at_rate`]).
        per_ns: f64,
        /// Calls of its tick.
        ticks: u64,
        /// The local time of each call of its tick.
        tick_times: Vec<u64>,
        /// The samples of every output read, in order.
        read_samples: Vec<usize>,
        /// What it says of its health.
        health: CardHealth,
        /// Its timing epoch ([`CardIo::timing_epoch`]).
        epoch: u32,
        /// Its output wait ([`CardIo::output_wait`]).
        wait: u32,
        /// One past the newest output frame it has written, if it says
        /// ([`CardIo::output_written`]); frames from there on read as
        /// silence.
        written: Option<u64>,
        /// Its frame count stopped at this frame, if it did.
        frozen: Option<f64>,
    }

    /// The Mac card's input lead and output lag, the fake card's by default
    /// (checked against the Mac card's own in `mac`'s tests).
    const MAC_LEAD: u32 = 144;
    const MAC_LAG: u32 = 48;
    /// The most channels the Mac card has, each way: what the engines of
    /// these tests are built for unless a test says otherwise.
    const MAC_MOST: usize = 256;

    impl FakeCard {
        /// With the Mac card's lead and lag.
        fn new(inputs: usize, outputs: usize) -> FakeCard {
            FakeCard::with_delays(inputs, outputs, MAC_LEAD, MAC_LAG)
        }

        fn with_delays(inputs: usize, outputs: usize, lead: u32, lag: u32) -> FakeCard {
            FakeCard {
                state: RefCell::new(Fake {
                    line: None,
                    channels: (inputs, outputs),
                    resized: None,
                    writes: Vec::new(),
                    reads: Vec::new(),
                    delays: (lead, lag),
                    delays_after: None,
                    per_ns: 48e-6,
                    ticks: 0,
                    tick_times: Vec::new(),
                    read_samples: Vec::new(),
                    health: CardHealth::default(),
                    epoch: 0,
                    wait: 0,
                    written: None,
                    frozen: None,
                }),
            }
        }

        /// Counting at `rate` Hz, for an engine run at that rate.
        fn at_rate(self, rate: u32) -> FakeCard {
            self.state.borrow_mut().per_ns = rate as f64 * 1e-9;
            self
        }

        fn take_writes(&self) -> Vec<(u64, Vec<f32>)> {
            std::mem::take(&mut self.state.borrow_mut().writes)
        }

        fn take_reads(&self) -> Vec<(u64, usize)> {
            std::mem::take(&mut self.state.borrow_mut().reads)
        }

        fn ticks(&self) -> u64 {
            self.state.borrow().ticks
        }

        /// Waits up to `wait` frames past its lag for its own output writes.
        fn with_wait(self, wait: u32) -> FakeCard {
            self.state.borrow_mut().wait = wait;
            self
        }

        /// Its frame count stops where it is at local time `now`.
        fn freeze(&self, now: i64) {
            let frame = self.frame_at(now);
            self.state.borrow_mut().frozen = Some(frame);
        }

        /// Has written its outputs up to (not including) card frame `head`.
        fn write_to(&self, head: u64) {
            self.state.borrow_mut().written = Some(head);
        }

        fn take_read_samples(&self) -> Vec<usize> {
            std::mem::take(&mut self.state.borrow_mut().read_samples)
        }

        fn set_health(&self, health: CardHealth) {
            self.state.borrow_mut().health = health;
        }

        /// The card's timing changes while it runs: a new input lead and
        /// output lag, and a new timing epoch.
        fn retime(&self, lead: u32, lag: u32) {
            let mut state = self.state.borrow_mut();
            state.delays = (lead, lag);
            state.epoch = state.epoch.wrapping_add(1);
        }

        /// The card takes new counts: it is stale until attached again.
        fn resize(&self, inputs: usize, outputs: usize) {
            self.state.borrow_mut().resized = Some((inputs, outputs));
        }
    }

    impl Reattach for FakeCard {
        fn reattach(&mut self) -> Reattached {
            let mut state = self.state.borrow_mut();
            if let Some(channels) = state.resized.take() {
                state.channels = channels;
            }
            if let Some(delays) = state.delays_after.take() {
                state.delays = delays;
            }
            Reattached::Counts(state.channels.0, state.channels.1)
        }
    }

    impl CardIo for FakeCard {
        fn channels(&self) -> (usize, usize) {
            self.state.borrow().channels
        }
        fn input_lead(&self) -> u32 {
            self.state.borrow().delays.0
        }
        fn output_lag(&self) -> u32 {
            self.state.borrow().delays.1
        }
        fn output_wait(&self) -> u32 {
            self.state.borrow().wait
        }
        fn output_written(&self) -> Option<u64> {
            self.state.borrow().written
        }
        fn tick(&self, now_local_ns: u64) {
            let mut state = self.state.borrow_mut();
            state.ticks += 1;
            state.tick_times.push(now_local_ns);
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            let state = self.state.borrow();
            if let Some(frame) = state.frozen {
                return frame;
            }
            match state.line {
                Some((at, frame, ratio)) => frame + (local_ns - at) as f64 * state.per_ns * ratio,
                None => 2_000_000.0 + (local_ns - START) as f64 * state.per_ns,
            }
        }
        fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
            self.state.borrow_mut().line = Some((local_ns, frame, ratio));
        }
        fn health(&self) -> CardHealth {
            self.state.borrow().health
        }
        fn timing_epoch(&self) -> u32 {
            self.state.borrow().epoch
        }
        fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
            if self.state.borrow().resized.is_some() {
                return Err(Stale);
            }
            self.state
                .borrow_mut()
                .writes
                .push((frame, samples.to_vec()));
            Ok(())
        }
        fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
            if self.state.borrow().resized.is_some() {
                return Err(Stale);
            }
            let outputs = self.state.borrow().channels.1;
            self.state
                .borrow_mut()
                .reads
                .push((frame, out.len() / outputs));
            self.state.borrow_mut().read_samples.push(out.len());
            let written = self.state.borrow().written.unwrap_or(u64::MAX);
            let mut real = 0;
            for (i, row) in out.chunks_exact_mut(outputs).enumerate() {
                let at = frame + i as u64;
                for (c, sample) in row.iter_mut().enumerate() {
                    *sample = if at < written { output(at, c) } else { 0.0 };
                }
                real += usize::from(at < written);
            }
            Ok(real)
        }
    }

    /// What the fake card's output holds at a frame and channel.
    fn output(frame: u64, channel: usize) -> f32 {
        (frame % 1_000_000) as f32 + 1.0 + channel as f32 * 0.25
    }

    /// A received sample, by RTP timestamp and channel; never zero, and
    /// each channel's apart from the others'.
    fn value(ts: u32, channel: usize) -> f32 {
        let v = (ts % 100_000) as f32 + 1.0;
        match channel {
            0 => v,
            1 => -v,
            _ => v + channel as f32 * 1_000_000.0,
        }
    }

    fn model(drift: f64) -> ClockModel {
        ClockModel {
            local_ref: START,
            ptp_ref: PTP_NOW,
            drift,
        }
    }

    /// A stream arriving as a sender on `model`'s clock would send it.
    struct Sender {
        writer: RingWriter,
        media: MediaClock,
        channels: usize,
        next: Option<u32>,
    }

    impl Sender {
        /// Two channels.
        fn new(writer: RingWriter, media: MediaClock) -> Sender {
            Sender::wide(writer, media, 2)
        }

        fn wide(writer: RingWriter, media: MediaClock, channels: usize) -> Sender {
            Sender {
                writer,
                media,
                channels,
                next: None,
            }
        }

        /// Puts every frame up to the present.
        fn run_to(&mut self, model: &ClockModel, now: i64) {
            let head = self.media.timestamp_at(model.ptp_ns(now));
            let from = *self.next.get_or_insert(head.wrapping_sub(4_800));
            let frames = head.wrapping_sub(from);
            let channels = self.channels;
            let samples: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    let ts = from.wrapping_add(i);
                    (0..channels).map(move |c| value(ts, c))
                })
                .collect();
            self.writer.put(from, &samples);
            self.next = Some(head);
        }
    }

    struct Bench<S = SendSlot> {
        engine: Engine<FakeCard, S>,
        shared: Arc<Shared>,
        back: HandBack<S>,
        returned: Receiver<Returned<S>>,
        now: i64,
    }

    impl Bench {
        fn new(clock: Clock, receives: usize, sends: usize) -> Bench {
            let capacity = Capacity {
                feeds: receives,
                sends,
            };
            Bench::on(FakeCard::new(6, 4), clock, capacity)
        }
    }

    impl<S> Bench<S> {
        fn on(card: FakeCard, clock: Clock, capacity: Capacity) -> Bench<S> {
            Bench::on_most(card, clock, capacity, MAC_MOST)
        }

        /// On an engine built for at most `most` channels each way.
        fn on_most(card: FakeCard, clock: Clock, capacity: Capacity, most: usize) -> Bench<S> {
            let shared = Arc::new(Shared::new(capacity));
            // The tests tell samples apart by values far beyond full
            // scale (see `value`), which headroom lets through unchanged;
            // the guard's own test turns it off.
            shared.card_headroom.store(true, Ordering::Relaxed);
            let engine = Engine::new(card, clock, capacity, shared.clone(), most).unwrap();
            let (back, returned) = sync_channel(16);
            let back = HandBack::new(back, capacity);
            Bench {
                engine,
                shared,
                back,
                returned,
                now: START,
            }
        }

        /// The engine run at `format` ([`Engine::at`]), before it runs.
        fn at(self, format: CardFormat) -> Bench<S> {
            let Bench {
                engine,
                shared,
                back,
                returned,
                now,
            } = self;
            Bench {
                engine: engine.at(format),
                shared,
                back,
                returned,
                now,
            }
        }

        /// Ticks each millisecond for `ms` ms, the sender (if any) keeping up.
        fn run(&mut self, ms: i64, mut sender: Option<(&mut Sender, &ClockModel)>) {
            for _ in 0..ms {
                self.now += MS;
                if let Some((sender, model)) = &mut sender {
                    sender.run_to(model, self.now);
                }
                self.engine.tick(self.now).unwrap();
            }
        }

        /// Ticks until the line locks, at most 10 s.
        fn settle(&mut self, mut sender: Option<(&mut Sender, &ClockModel)>) {
            for _ in 0..10_000 {
                self.run(1, sender.as_mut().map(|(s, m)| (&mut **s, *m)));
                if self.shared.line_state.load(Ordering::Relaxed) == 2 {
                    return;
                }
            }
            panic!("never locked");
        }

        fn command(&mut self, command: ToEngine<S>) {
            self.engine.command(command, &mut self.back);
        }

        /// Every card input frame written since last asked, in order.
        fn rows(&self) -> Vec<(u64, Vec<f32>)> {
            let inputs = self.engine.card.channels().0;
            self.engine
                .card
                .take_writes()
                .into_iter()
                .flat_map(|(first, samples)| {
                    samples
                        .chunks_exact(inputs)
                        .enumerate()
                        .map(|(i, row)| (first + i as u64, row.to_vec()))
                        .collect::<Vec<_>>()
                })
                .collect()
        }

        /// The RTP timestamp a feed on `media` read at 480 frames behind is
        /// heard at card frame `frame`.
        fn heard(&self, frame: u64, media: MediaClock) -> u32 {
            let media_frame = self.engine.line.media_frame(frame as i64).unwrap();
            media.timestamp(media_frame).wrapping_sub(480)
        }
    }

    fn feed(
        first_channel: usize,
        reader: anyway_stream::ring::RingReader,
        media: MediaClock,
    ) -> InputFeed {
        InputFeed::span(first_channel, 2, reader, media, 480)
    }

    /// Every write is the next stretch of frames: forward, each frame once.
    fn assert_forward(writes: &[(u64, Vec<f32>)], inputs: usize, from: Option<u64>) -> u64 {
        let mut next = from;
        for (frame, samples) in writes {
            if let Some(next) = next {
                assert!(*frame >= next, "frame {frame} written again (next {next})");
            }
            next = Some(frame + (samples.len() / inputs) as u64);
        }
        next.unwrap_or(0)
    }

    #[test]
    fn a_feed_is_heard_on_its_channels_only_and_falls_silent_when_removed() {
        let model = model(20e-6);
        let mut bench = Bench::new(Clock::Fixed(model), 1, 0);
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 1_234,
        };
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, media);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(3, reader, media),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.engine.card.take_writes();
        bench.run(200, Some((&mut sender, &model)));
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        let end = assert_forward(&writes, 6, None);
        for (first, samples) in &writes {
            for (i, row) in samples.as_chunks::<6>().0.iter().enumerate() {
                let card_frame = *first + i as u64;
                let media_frame = bench.engine.line.media_frame(card_frame as i64).unwrap();
                let ts = media.timestamp(media_frame).wrapping_sub(480);
                let want = [0.0, 0.0, 0.0, value(ts, 0), value(ts, 1), 0.0];
                assert_eq!(*row, want, "card frame {card_frame}");
            }
        }
        assert!(take_peak(&bench.shared.receive_peaks[0]) > 0.0);
        let lead = bench.shared.lead_min.load(Ordering::Relaxed);
        assert!((0..=MAC_LEAD as i64).contains(&lead), "lead {lead}");

        bench.command(ToEngine::Unfeed(0));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Feed(_))));
        bench.run(100, Some((&mut sender, &model)));
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        assert_forward(&writes, 6, Some(end));
        assert!(writes.iter().all(|(_, s)| s.iter().all(|&v| v == 0.0)));
    }

    /// A feed kept on the card while its interface is away: no packet is
    /// written to its ring, and once the audio already there has played
    /// (its 10 ms read delay) the card's inputs get silence, never the
    /// last audio again; when packets come again, they are heard.
    #[test]
    fn a_feed_kept_while_no_packets_come_gives_silence_not_old_audio() {
        let model = model(0.0);
        let mut bench = Bench::new(Clock::Fixed(model), 1, 0);
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 0,
        };
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, media);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(3, reader, media),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.run(100, Some((&mut sender, &model)));
        bench.engine.card.take_writes();
        // Away for 2 s: nothing written.
        bench.run(20, None);
        bench.engine.card.take_writes();
        bench.run(2_000, None);
        let writes = bench.rows();
        assert!(!writes.is_empty());
        assert!(
            writes.iter().all(|(_, row)| row.iter().all(|&v| v == 0.0)),
            "audio played while no packet came"
        );
        // Back: the sender's packets from now on are heard.
        sender.next = None;
        bench.run(100, Some((&mut sender, &model)));
        let rows = bench.rows();
        assert!(rows.iter().any(|(_, row)| row[3] != 0.0));
    }

    #[test]
    fn a_send_cuts_its_channels_from_the_history_and_is_silent_while_settling() {
        let model = model(-30e-6);
        let mut bench = Bench::new(Clock::Fixed(model), 0, 1);
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let frame = MEDIA.frame(model.ptp_ns(START)) - 48;
        // The Mac card's output lag and two packets: 48 + 96.
        {
            let mut cut = bench.engine.cut(&[1, 2], &bench.shared.sends[0]);
            let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
            assert_eq!(taken, frame - 144);
        }
        assert!(samples.iter().all(|&s| s == 0.0));
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 1);

        bench.settle(None);
        bench.run(20, None);
        // The packet whose last frame is now.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        let mut cut = bench.engine.cut(&[1, 2], &bench.shared.sends[0]);
        let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
        assert_eq!(taken, frame - 144);
        let card_frame = bench.engine.line.card_frame(taken).unwrap() as u64;
        for (i, row) in samples.as_chunks::<2>().0.iter().enumerate() {
            let f = card_frame + i as u64;
            assert_eq!(*row, [output(f, 1), output(f, 2)], "card frame {f}");
        }
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 1);
        assert!(take_peak(&bench.shared.sends[0].peak) > 0.0);
    }

    /// M1: a re-rate makes the line again, and the count of resyncs since
    /// the start goes on from where it was.
    #[test]
    fn a_re_rate_keeps_the_count_of_resyncs() {
        let first = model(20e-6);
        let mut bench = Bench::new(Clock::Fixed(first), 1, 0);
        bench.settle(None);
        let ptp = ClockModel {
            local_ref: bench.now,
            ptp_ref: first.ptp_ns(bench.now) + 5 * MS,
            drift: -20e-6,
        };
        bench.command(ToEngine::Clock(Clock::Fixed(ptp)));
        bench.run(1, None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
        let Bench {
            engine,
            shared,
            mut now,
            ..
        } = bench;
        let mut engine = engine.rerated(CardFormat::new(96_000, 1000).unwrap());
        now += MS;
        let _ = engine.tick(now);
        assert_eq!(engine.line.resyncs(), 1);
        assert_eq!(shared.resyncs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_new_clock_takes_the_feeds_off_and_writes_nothing_until_locked_again() {
        let first = model(20e-6);
        let mut bench = Bench::new(Clock::Fixed(first), 1, 0);
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, reader, MEDIA),
        });
        bench.settle(Some((&mut sender, &first)));
        bench.run(50, Some((&mut sender, &first)));
        let end = assert_forward(&bench.engine.card.take_writes(), 6, None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);

        // PTP takes over: another clock, 5 ms and 40 ppm away.
        let ptp = ClockModel {
            local_ref: bench.now,
            ptp_ref: first.ptp_ns(bench.now) + 5 * MS,
            drift: -20e-6,
        };
        bench.command(ToEngine::Clock(Clock::Fixed(ptp)));
        let mut feeds = 0;
        let mut clocks = 0;
        while let Ok(item) = bench.returned.try_recv() {
            match item {
                Returned::Feed(_) => feeds += 1,
                Returned::Clock(_) => clocks += 1,
                Returned::Sends(_) | Returned::Send { .. } => unreachable!(),
            }
        }
        assert_eq!((feeds, clocks), (1, 1));
        bench.run(1, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 1);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
        // Settling: nothing written at all.
        let mut settling_ms = 0;
        while bench.shared.line_state.load(Ordering::Relaxed) != 2 {
            bench.run(1, None);
            settling_ms += 1;
            assert!(settling_ms < 10_000, "never locked again");
            if bench.shared.line_state.load(Ordering::Relaxed) != 2 {
                assert!(bench.engine.card.take_writes().is_empty());
            }
        }
        assert!(settling_ms > 1_000, "locked again too soon");
        bench.engine.card.take_writes();
        bench.run(50, None);
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        // Forward from what was written before, and silent: the old feed is gone.
        assert_forward(&writes, 6, Some(end));
        assert!(writes.iter().all(|(_, s)| s.iter().all(|&v| v == 0.0)));
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn with_no_clock_the_card_runs_on_its_own_and_nothing_is_written() {
        let mut bench = Bench::new(Clock::None, 1, 0);
        bench.run(3_000, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        assert!(bench.engine.card.take_writes().is_empty());
        let (_, _, ratio) = bench.engine.card.state.borrow().line.unwrap();
        assert_eq!(ratio, 1.0);
        // The first clock is no change of clock: no resync.
        bench.command(ToEngine::Clock(Clock::Fixed(model(10e-6))));
        bench.settle(None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_stalled_pass_is_counted_with_its_deficit_and_the_gap_before_it() {
        let mut bench = Bench::new(Clock::Fixed(model(0.0)), 0, 0);
        bench.settle(None);
        bench.run(100, None);
        let lead = MAC_LEAD as i64;
        assert_eq!(bench.shared.input_behind.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.pass_gap_most_ns.load(Ordering::Relaxed), MS);
        bench.shared.lead_min.store(i64::MAX, Ordering::Relaxed);
        // A 10 ms stall: the pass comes 11 ms (528 frames) after the last,
        // which wrote a lead ahead.
        bench.now += 10 * MS;
        bench.run(1, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.shared.input_behind.load(Ordering::Relaxed), 1);
        let deficit = bench.shared.input_deficit_most.load(Ordering::Relaxed) as i64;
        assert!(
            (528 - lead - 1..=528 - lead + 1).contains(&deficit),
            "{deficit}"
        );
        // Not in the least lead: that pass was not ahead.
        assert_eq!(bench.shared.lead_min.load(Ordering::Relaxed), i64::MAX);
        assert_eq!(
            bench.shared.pass_gap_most_ns.load(Ordering::Relaxed),
            11 * MS
        );
        assert_eq!(bench.shared.pass_gap_ns.swap(0, Ordering::Relaxed), 11 * MS);
        // Back to a pass a millisecond: ahead again, nothing more counted.
        bench.run(100, None);
        assert_eq!(bench.shared.input_behind.load(Ordering::Relaxed), 1);
        assert_eq!(bench.shared.pass_gap_ns.load(Ordering::Relaxed), MS);
        assert!(bench.shared.lead_min.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn a_stall_leaves_unwritten_only_its_deficit_and_a_packet_not_a_lead() {
        // (rate, lead): the Mac card's lead, the Windows card's host lead,
        // PipeWire's (a 5-packet cycle and 2 packets) at 48 kHz, and
        // PipeWire's at 192 kHz, where a packet is 192 frames.
        for (rate, lead) in [
            (48_000, MAC_LEAD),
            (48_000, 240),
            (48_000, 336),
            (192_000, 1_344),
        ] {
            let format = CardFormat::new(rate, 1000).unwrap();
            let packet = format.packet_frames() as u64;
            let card = FakeCard::with_delays(6, 4, lead, MAC_LAG).at_rate(rate);
            let capacity = Capacity { feeds: 0, sends: 0 };
            let mut bench: Bench = Bench::on(card, Clock::Fixed(model(0.0)), capacity).at(format);
            bench.settle(None);
            for stall_ms in [6, 10, 20] {
                bench.run(100, None);
                let end = assert_forward(&bench.engine.card.take_writes(), 6, None);
                let behind = bench.shared.input_behind.load(Ordering::Relaxed);
                bench.shared.input_deficit_most.store(0, Ordering::Relaxed);
                // The pass comes stall_ms + 1 ms after the last, which
                // wrote a lead ahead.
                bench.now += stall_ms * MS;
                bench.run(1, None);
                let why = format!("{rate} Hz, lead {lead}, stall {stall_ms} ms");
                assert_eq!(
                    bench.shared.input_behind.load(Ordering::Relaxed),
                    behind + 1,
                    "{why}: not behind"
                );
                let deficit = bench.shared.input_deficit_most.load(Ordering::Relaxed);
                let interval = (stall_ms as u64 + 1) * rate as u64 / 1000;
                assert!(
                    deficit.abs_diff(interval - lead as u64) <= 1,
                    "{why}: deficit {deficit}"
                );
                // The stall's own pass writes from a packet past the card's
                // frame: what the card reads unwritten is the deficit and
                // that packet, not the deficit and a whole lead.
                let writes = bench.engine.card.take_writes();
                assert!(!writes.is_empty(), "{why}: the pass wrote nothing");
                let first = writes[0].0;
                assert_eq!(first - end, deficit + packet, "{why}");
                // Then written forward, up to the lead again.
                let next = assert_forward(&writes, 6, Some(first));
                bench.shared.lead_min.store(i64::MAX, Ordering::Relaxed);
                bench.run(5, None);
                assert_forward(&bench.engine.card.take_writes(), 6, Some(next));
                let ahead = bench.shared.lead_min.load(Ordering::Relaxed);
                assert!(
                    ahead >= lead as i64 - packet as i64 - 1,
                    "{why}: {ahead} ahead"
                );
            }
        }
    }

    #[test]
    fn a_pass_that_finds_the_card_at_its_next_frame_leaves_a_packet_unwritten() {
        // The Windows card's lead of 240 frames (5 ms): a pass 5 ms after
        // the last finds the card at the frame it was to write next.
        let card = FakeCard::with_delays(6, 4, 240, MAC_LAG);
        let capacity = Capacity { feeds: 0, sends: 0 };
        let mut bench: Bench = Bench::on(card, Clock::Fixed(model(0.0)), capacity);
        bench.settle(None);
        bench.run(100, None);
        let end = assert_forward(&bench.engine.card.take_writes(), 6, None);
        bench.now += 4 * MS;
        bench.run(1, None);
        let behind = bench.shared.input_behind.load(Ordering::Relaxed);
        let deficit = bench.shared.input_deficit_most.load(Ordering::Relaxed);
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        assert_eq!((behind, deficit), (1, 0));
        assert_eq!(writes[0].0 - end, 48);
    }

    #[test]
    fn a_lead_shorter_than_a_packet_or_none_restarts_at_the_lead_and_writes_nothing() {
        // A pass a millisecond (48 frames) and a lead under that: every pass
        // finds the card past what was written, and the restart is the
        // lead itself (a packet past the card's frame is beyond it), as it
        // was before: nothing is written. Not a lead any card gives.
        for lead in [24, 0] {
            let card = FakeCard::with_delays(6, 4, lead, MAC_LAG);
            let capacity = Capacity { feeds: 0, sends: 0 };
            let mut bench: Bench = Bench::on(card, Clock::Fixed(model(0.0)), capacity);
            bench.settle(None);
            bench.run(100, None);
            assert!(bench.engine.card.take_writes().is_empty(), "lead {lead}");
            let present = bench.engine.present(bench.now).unwrap();
            assert_eq!(
                bench.engine.next_in,
                Some(present + lead as u64),
                "lead {lead}"
            );
            assert!(
                bench.shared.input_behind.load(Ordering::Relaxed) >= 99,
                "lead {lead}"
            );
        }
    }

    #[test]
    fn a_sleep_of_the_machine_is_no_pass_gap_and_settling_is_no_fall_behind() {
        let mut bench = Bench::new(Clock::Fixed(model(0.0)), 0, 0);
        bench.settle(None);
        bench.run(10, None);
        bench.engine.sleep_for_test(5_000 * MS);
        bench.now += 5_000 * MS;
        bench.run(1, None);
        assert_eq!(bench.shared.pass_gap_most_ns.load(Ordering::Relaxed), MS);
        // The sleep unlocked the line: locked again, it begins a lead
        // ahead, which is not falling behind.
        bench.settle(None);
        bench.run(10, None);
        assert_eq!(bench.shared.input_behind.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.input_deficit_most.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn no_command_is_dropped_or_reordered_when_the_queue_is_full() {
        let (to, from) = sync_channel(2);
        let mut outbox: Outbox<u8> = Outbox::new();
        outbox.push(ToEngine::Unfeed(0));
        outbox.push(ToEngine::Send { slot: 1, send: 7 });
        outbox.push(ToEngine::Unsend(2));
        outbox.push(ToEngine::Unfeed(3));
        outbox.push(ToEngine::Send { slot: 4, send: 8 });
        // Each command, by the slot it names.
        let take = |got: &mut Vec<usize>| {
            while let Ok(command) = from.try_recv() {
                got.push(match command {
                    ToEngine::Unfeed(slot) | ToEngine::Unsend(slot) => slot,
                    ToEngine::Send { slot, .. } => slot,
                    _ => unreachable!(),
                });
            }
        };
        outbox.flush(&to);
        let mut got = Vec::new();
        take(&mut got);
        assert_eq!(got, [0, 1]);
        assert_eq!(outbox.pending.len(), 3);
        // Later passes send the rest, in order, as room is made.
        outbox.flush(&to);
        take(&mut got);
        outbox.flush(&to);
        take(&mut got);
        assert_eq!(got, [0, 1, 2, 3, 4]);
        assert_eq!(outbox.pending.len(), 0);
    }

    #[test]
    fn the_queues_hold_everything_one_pass_can_send_and_hand_back() {
        for feeds in [0, 1, 16, 256] {
            for sends in [0, 1, 16, 256] {
                let (commands, back) = queue_sizes(Capacity { feeds, sends });
                // A takeover (a clock, the sends, a feed for every slot), or
                // a command for every slot.
                assert!(commands >= feeds + 2);
                assert!(commands >= feeds + sends);
                // Between two drains: two queues' worth of commands each
                // handing one item back, every feed that was on the card and
                // the old clock, every send and their list.
                assert!(back > 2 * commands + feeds.max(sends) + 1);
            }
        }
    }

    #[test]
    fn a_packet_cut_before_the_history_holds_it_is_counted_as_without_audio() {
        let model = model(0.0);
        let mut bench = Bench::new(Clock::Fixed(model), 0, 1);
        bench.settle(None);
        bench.run(20, None);
        // Well ahead of what has been read from the card.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) + 4_800;
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let silent = bench.shared.sends[0].silent.load(Ordering::Relaxed);
        let mut cut = bench.engine.cut(&[0, 1], &bench.shared.sends[0]);
        cut.fill(frame, &model, &MEDIA, &mut samples);
        assert!(samples.iter().all(|&s| s == 0.0));
        assert_eq!(
            bench.shared.sends[0].silent.load(Ordering::Relaxed),
            silent + 1
        );
    }

    #[test]
    fn a_feed_for_a_slot_that_has_one_replaces_it() {
        let model = model(0.0);
        let mut bench = Bench::new(Clock::Fixed(model), 1, 0);
        let (w1, r1) = ring(2, 48_000);
        let (w2, r2) = ring(2, 48_000);
        let mut first = Sender::new(w1, MEDIA);
        let mut second = Sender::new(w2, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, r1, MEDIA),
        });
        bench.settle(Some((&mut first, &model)));
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(2, r2, MEDIA),
        });
        // The old feed is handed back; the slot holds the new one alone.
        match bench.returned.try_recv() {
            Ok(Returned::Feed(old)) => assert_eq!(*old.map, [0, 1]),
            _ => panic!("the old feed is handed back"),
        }
        assert!(bench.returned.try_recv().is_err());
        assert_eq!(bench.engine.feeds.len(), 1);
        assert_eq!(bench.engine.feed_slots, [0]);
        bench.engine.card.take_writes();
        bench.run(100, Some((&mut second, &model)));
        let writes = bench.engine.card.take_writes();
        let rows: Vec<[f32; 6]> = writes
            .iter()
            .flat_map(|(_, s)| s.as_chunks::<6>().0.to_vec())
            .collect();
        assert!(rows
            .iter()
            .all(|r| r[0] == 0.0 && r[1] == 0.0 && r[4] == 0.0));
        assert!(rows.iter().any(|r| r[2] != 0.0 && r[3] != 0.0));
    }

    #[test]
    fn what_cannot_be_handed_back_is_kept_and_no_command_taken_until_it_is() {
        let capacity = Capacity { feeds: 3, sends: 3 };
        let shared = Arc::new(Shared::new(capacity));
        let mut engine =
            Engine::new(FakeCard::new(6, 4), Clock::None, capacity, shared, MAC_MOST).unwrap();
        // A main thread that stalled: the queue back has room for one.
        let (back, returned) = sync_channel(1);
        let mut back: HandBack<u8> = HandBack::new(back, capacity);
        let room = back.kept.capacity();
        assert!(room > 3, "room for the old clock and every feed");
        let (to, commands) = sync_channel(16);
        to.try_send(ToEngine::Send { slot: 1, send: 7 })
            .ok()
            .unwrap();
        for slot in 0..3 {
            to.try_send(ToEngine::Feed {
                slot,
                feed: feed(0, ring(2, 4_800).1, MEDIA),
            })
            .ok()
            .unwrap();
        }
        // A new clock hands back the old one and the three feeds.
        to.try_send(ToEngine::Clock(Clock::Fixed(model(0.0))))
            .ok()
            .unwrap();
        to.try_send(ToEngine::Unfeed(0)).ok().unwrap();
        to.try_send(ToEngine::Unsend(1)).ok().unwrap();
        take_commands(&mut engine, &commands, &mut back);
        assert_eq!(engine.feeds.len(), 0);
        assert_eq!(back.kept.len(), 3);
        // Kept without allocating, and the next command waits.
        assert_eq!(back.kept.capacity(), room);
        take_commands(&mut engine, &commands, &mut back);
        assert_eq!(back.kept.len(), 3);
        assert_eq!(engine.sends, [None, Some(7), None]);
        let mut got = Vec::new();
        for _ in 0..10 {
            if let Ok(item) = returned.try_recv() {
                got.push(match item {
                    Returned::Clock(_) => "clock",
                    Returned::Feed(_) => "feed",
                    Returned::Send { send: 7, .. } => "send 7",
                    _ => "other",
                });
            }
            take_commands(&mut engine, &commands, &mut back);
        }
        // Nothing dropped, in order: the clock, then the three feeds, then
        // (the Unfeed having handed back nothing) the send stopped.
        assert_eq!(got, ["clock", "feed", "feed", "feed", "send 7"]);
        assert!(back.kept.is_empty());
        assert_eq!(engine.sends, [None, None, None]);
        assert!(commands.try_recv().is_err());
        assert!(returned.try_recv().is_err());
    }

    #[test]
    fn new_sends_count_from_zero() {
        let capacity = Capacity { feeds: 0, sends: 2 };
        let shared = Arc::new(Shared::new(capacity));
        let mut engine = Engine::new(
            FakeCard::new(6, 4),
            Clock::None,
            capacity,
            shared.clone(),
            MAC_MOST,
        )
        .unwrap();
        let (back, returned) = sync_channel(8);
        let mut back: HandBack<u8> = HandBack::new(back, capacity);
        let (to, commands) = sync_channel(4);
        to.try_send(ToEngine::Sends(vec![1u8])).ok().unwrap();
        take_commands(&mut engine, &commands, &mut back);
        assert_eq!(engine.sends, [Some(1), None]);
        assert!(matches!(returned.try_recv(), Ok(Returned::Sends(v)) if v.is_empty()));
        shared.sends[0].sent.store(5_000, Ordering::Relaxed);
        shared.sends[1].sent.store(6_000, Ordering::Relaxed);
        to.try_send(ToEngine::Sends(vec![2u8])).ok().unwrap();
        take_commands(&mut engine, &commands, &mut back);
        assert_eq!(engine.sends, [Some(2), None]);
        assert_eq!(shared.sends[0].sent.load(Ordering::Relaxed), 0);
        assert_eq!(shared.sends[1].sent.load(Ordering::Relaxed), 0);
        // The old send, then the list it came in, emptied.
        assert!(matches!(
            returned.try_recv(),
            Ok(Returned::Send {
                slot: 0,
                send: 1,
                why: LetGo::Superseded
            })
        ));
        assert!(matches!(returned.try_recv(), Ok(Returned::Sends(v)) if v.is_empty()));
        // A send put in a slot counts from 0 too, and leaves the others.
        shared.sends[0].sent.store(5_000, Ordering::Relaxed);
        to.try_send(ToEngine::Send { slot: 1, send: 3 })
            .ok()
            .unwrap();
        take_commands(&mut engine, &commands, &mut back);
        assert_eq!(engine.sends, [Some(2), Some(3)]);
        assert_eq!(shared.sends[0].sent.load(Ordering::Relaxed), 5_000);
        assert_eq!(shared.sends[1].sent.load(Ordering::Relaxed), 0);
        assert!(returned.try_recv().is_err());
    }

    #[test]
    fn a_held_clock_keeps_the_line_and_the_feeds() {
        struct Source(ClockModel);
        impl ClockSource for Source {
            fn clock(&self) -> Option<ClockModel> {
                Some(self.0)
            }
            fn try_clock(&self) -> Option<Option<ClockModel>> {
                Some(Some(self.0))
            }
        }
        let model = model(15e-6);
        let mut bench = Bench::new(Clock::Source(Arc::new(Source(model))), 1, 0);
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, reader, MEDIA),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.command(ToEngine::Clock(Clock::Held));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Clock(_))));
        assert!(bench.returned.try_recv().is_err());
        bench.engine.card.take_writes();
        bench.run(100, Some((&mut sender, &model)));
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
        let writes = bench.engine.card.take_writes();
        assert!(writes.iter().any(|(_, s)| s.iter().any(|&v| v != 0.0)));
    }
    /// A clock source whose answer a test sets.
    struct Settable(std::sync::Mutex<Option<Option<ClockModel>>>);

    impl Settable {
        fn new(model: ClockModel) -> Arc<Settable> {
            Arc::new(Settable(std::sync::Mutex::new(Some(Some(model)))))
        }

        fn gives(&self, answer: Option<ClockModel>) {
            *self.0.lock().unwrap() = Some(answer);
        }
    }

    impl ClockSource for Settable {
        fn clock(&self) -> Option<ClockModel> {
            self.0.lock().unwrap().flatten()
        }
        fn try_clock(&self) -> Option<Option<ClockModel>> {
            *self.0.lock().unwrap()
        }
    }

    const SLEPT: i64 = 3_000_000_000;

    #[test]
    fn after_a_sleep_this_machines_clock_moves_on_by_it_and_the_sends_are_cut_again() {
        let model = model(0.0);
        let mut bench = Bench::new(Clock::Fixed(model), 0, 1);
        bench.settle(None);
        bench.run(50, None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
        // The machine slept 3 s: the local clock stopped, the network's
        // time ran on.
        bench.engine.sleep_for_test(SLEPT);
        bench.run(1, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 1);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
        let moved = ClockModel {
            ptp_ref: model.ptp_ref + SLEPT,
            ..model
        };
        assert_eq!(bench.engine.model(), Some(moved));
        // Settled again on the moved clock: a packet a free-running send
        // of the library cuts after the sleep (its time moved on by it
        // too) carries the card's output.
        bench.settle(None);
        bench.run(20, None);
        let frame = MEDIA.frame(moved.ptp_ns(bench.now)) - 48;
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let mut cut = bench.engine.cut(&[1, 2], &bench.shared.sends[0]);
        let taken = cut.fill(frame, &moved, &MEDIA, &mut samples);
        let card_frame = bench.engine.line.card_frame(taken).unwrap() as u64;
        for (i, row) in samples.as_chunks::<2>().0.iter().enumerate() {
            let f = card_frame + i as u64;
            assert_eq!(*row, [output(f, 1), output(f, 2)], "card frame {f}");
        }
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn after_a_sleep_a_clocks_time_from_before_it_is_neither_held_nor_taken_again() {
        let before = model(15e-6);
        let source = Settable::new(before);
        let mut bench = Bench::new(Clock::Source(source.clone()), 1, 0);
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, reader, MEDIA),
        });
        bench.settle(Some((&mut sender, &before)));
        bench.run(50, Some((&mut sender, &before)));
        assert!(!bench.engine.card.take_writes().is_empty());
        // Asleep, then awake: the source still gives its time from before
        // (a PTP service before its first pass after the wake). It is not
        // taken: the card runs on its own, and nothing is written.
        bench.engine.sleep_for_test(SLEPT);
        bench.run(100, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 1);
        assert!(bench.engine.card.take_writes().is_empty());
        // The source has no time (the service saw the sleep): still nothing.
        source.gives(None);
        bench.run(100, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        // A time after the sleep: taken, the card settles on it, and the
        // feed is heard again by it.
        let after = ClockModel {
            local_ref: bench.now,
            ptp_ref: before.ptp_ns(bench.now) + SLEPT,
            drift: before.drift,
        };
        source.gives(Some(after));
        let mut sender = Sender::new(sender.writer, MEDIA);
        bench.settle(Some((&mut sender, &after)));
        bench.engine.card.take_writes();
        bench.run(50, Some((&mut sender, &after)));
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        for (first, samples) in &writes {
            for (i, row) in samples.as_chunks::<6>().0.iter().enumerate() {
                let ts = bench.heard(*first + i as u64, MEDIA);
                assert_eq!(*row, [value(ts, 0), value(ts, 1), 0.0, 0.0, 0.0, 0.0]);
            }
        }
        // A lock lost after that holds the new time, as before.
        source.gives(None);
        bench.run(10, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn after_a_sleep_a_new_time_is_taken_at_once_and_a_held_or_no_clock_holds_nothing() {
        // A source that gives a new time without first giving none (a
        // stream's own clock): taken at once.
        let before = model(0.0);
        let source = Settable::new(before);
        let mut bench = Bench::new(Clock::Source(source.clone()), 0, 0);
        bench.settle(None);
        bench.engine.sleep_for_test(SLEPT);
        bench.run(1, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        let after = ClockModel {
            ptp_ref: before.ptp_ref + SLEPT,
            ..before
        };
        source.gives(Some(after));
        bench.run(1, None);
        assert_eq!(bench.engine.model(), Some(after));
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 1);
        // A held clock's model, from before a sleep, is dropped.
        bench.settle(None);
        bench.command(ToEngine::Clock(Clock::Held));
        bench.run(10, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        bench.engine.sleep_for_test(SLEPT);
        bench.run(1, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        assert_eq!(bench.engine.model(), None);
        // With no clock there is nothing to drop: no resync.
        let mut bench = Bench::new(Clock::None, 0, 0);
        bench.run(10, None);
        bench.engine.sleep_for_test(SLEPT);
        bench.run(10, None);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_engine_reads_the_processs_record_of_sleeps_and_finds_none_on_a_machine_awake() {
        let mut bench = Bench::new(Clock::Fixed(model(0.0)), 0, 0);
        bench.run(100, None);
        assert_eq!(bench.engine.slept(), None);
        assert_eq!(
            bench.engine.sleeps.seen(),
            anyway_stream::sleep::monitor().sleeps()
        );
    }

    #[test]
    fn a_feed_lands_on_the_inputs_its_map_names() {
        let model = model(10e-6);
        let capacity = Capacity { feeds: 1, sends: 0 };
        let mut bench: Bench = Bench::on(FakeCard::new(8, 4), Clock::Fixed(model), capacity);
        let (writer, reader) = ring(4, 48_000);
        let mut sender = Sender::wide(writer, MEDIA, 4);
        let mut feed = InputFeed::span(0, 4, reader, MEDIA, 480);
        feed.map = Box::new([5, NO_INPUT, 0, 2]);
        bench.command(ToEngine::Feed { slot: 0, feed });
        bench.settle(Some((&mut sender, &model)));
        bench.rows();
        bench.run(100, Some((&mut sender, &model)));
        let rows = bench.rows();
        assert!(!rows.is_empty());
        for (frame, row) in rows {
            let ts = bench.heard(frame, MEDIA);
            let (one, three, four) = (value(ts, 0), value(ts, 2), value(ts, 3));
            let want = [three, 0.0, four, 0.0, 0.0, one, 0.0, 0.0];
            assert_eq!(row, want, "card frame {frame}");
        }
        assert!(take_peak(&bench.shared.receive_peaks[0]) > 0.0);
    }

    #[test]
    fn what_reaches_the_card_is_clamped_to_full_scale_unless_given_headroom() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 1, sends: 0 };
        let mut bench: Bench = Bench::on(FakeCard::new(2, 0), Clock::Fixed(model), capacity);
        bench.shared.card_headroom.store(false, Ordering::Relaxed);
        let (writer, reader) = ring(2, 48_000);
        // Channel 0 above full scale, channel 1 below it.
        let mut sender = Sender::new(writer, MEDIA);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(0, reader, MEDIA),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.rows();
        bench.run(20, Some((&mut sender, &model)));
        let rows = bench.rows();
        assert!(!rows.is_empty());
        for (frame, row) in &rows {
            assert_eq!(row, &[1.0, -1.0], "card frame {frame}");
        }
        let clamped = bench.shared.card_guard.read().clamped;
        assert!(clamped >= 2 * rows.len() as u64, "{clamped}");
        assert_eq!(bench.shared.card_guard.read().non_finite, 0);

        // With headroom they reach the card as they were.
        bench.shared.card_headroom.store(true, Ordering::Relaxed);
        bench.run(20, Some((&mut sender, &model)));
        let rows = bench.rows();
        assert!(!rows.is_empty());
        for (frame, row) in rows {
            let ts = bench.heard(frame, MEDIA);
            assert_eq!(row, [value(ts, 0), value(ts, 1)], "card frame {frame}");
        }
    }

    #[test]
    fn a_later_feed_takes_only_the_inputs_it_names() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 2, sends: 0 };
        let mut bench: Bench = Bench::on(FakeCard::new(8, 4), Clock::Fixed(model), capacity);
        let media_b = MediaClock {
            sample_rate: 48_000,
            offset: 50_000,
        };
        let (wa, ra) = ring(4, 48_000);
        let (wb, rb) = ring(4, 48_000);
        let mut a = Sender::wide(wa, MEDIA, 4);
        let mut b = Sender::wide(wb, media_b, 4);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: InputFeed::span(0, 4, ra, MEDIA, 480),
        });
        bench.command(ToEngine::Feed {
            slot: 1,
            feed: InputFeed::span(2, 4, rb, media_b, 480),
        });
        // Nothing is handed back: A keeps its slot, and the inputs B did
        // not name.
        assert!(bench.returned.try_recv().is_err());
        assert_eq!(*bench.engine.feeds[0].map, [0, 1, NO_INPUT, NO_INPUT]);
        assert_eq!(*bench.engine.feeds[1].map, [2, 3, 4, 5]);
        for _ in 0..10_000 {
            bench.now += MS;
            a.run_to(&model, bench.now);
            b.run_to(&model, bench.now);
            bench.engine.tick(bench.now).unwrap();
            if bench.shared.line_state.load(Ordering::Relaxed) == 2 {
                break;
            }
        }
        bench.rows();
        for _ in 0..100 {
            bench.now += MS;
            a.run_to(&model, bench.now);
            b.run_to(&model, bench.now);
            bench.engine.tick(bench.now).unwrap();
        }
        let rows = bench.rows();
        assert!(!rows.is_empty());
        for (frame, row) in rows {
            let (ts_a, ts_b) = (bench.heard(frame, MEDIA), bench.heard(frame, media_b));
            let want = [
                value(ts_a, 0),
                value(ts_a, 1),
                value(ts_b, 0),
                value(ts_b, 1),
                value(ts_b, 2),
                value(ts_b, 3),
                0.0,
                0.0,
            ];
            assert_eq!(row, want, "card frame {frame}");
        }
    }

    #[test]
    fn a_feed_that_does_not_fit_the_card_takes_no_inputs_from_the_others() {
        let capacity = Capacity { feeds: 2, sends: 0 };
        let mut bench: Bench = Bench::on(FakeCard::new(8, 4), Clock::Fixed(model(0.0)), capacity);
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: InputFeed::span(0, 4, ring(4, 4_800).1, MEDIA, 480),
        });
        // Input 8 is past the card: this feed writes nothing, so it wins
        // no input either.
        let mut past = InputFeed::span(2, 2, ring(2, 4_800).1, MEDIA, 480);
        past.map = Box::new([2, 8]);
        bench.command(ToEngine::Feed {
            slot: 1,
            feed: past,
        });
        assert!(bench.returned.try_recv().is_err());
        assert_eq!(*bench.engine.feeds[0].map, [0, 1, 2, 3]);
        assert_eq!(*bench.engine.feeds[1].map, [2, 8]);
    }

    #[test]
    fn sends_let_go_say_why_and_a_new_send_counts_from_zero() {
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut bench: Bench<u8> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model(0.0)), capacity);
        bench.command(ToEngine::Sends(vec![1, 2]));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Sends(v)) if v.is_empty()));
        bench.shared.sends[1].silent.store(9, Ordering::Relaxed);
        bench.shared.sends[1].sent.store(9, Ordering::Relaxed);
        // Replaced or stopped by a command for its slot: removed.
        bench.command(ToEngine::Send { slot: 1, send: 3 });
        bench.command(ToEngine::Unsend(0));
        let back: Vec<_> = std::iter::from_fn(|| bench.returned.try_recv().ok())
            .map(|item| match item {
                Returned::Send { slot, send, why } => (slot, send, why),
                _ => panic!("a send"),
            })
            .collect();
        assert_eq!(back, [(1, 2, LetGo::Removed), (0, 1, LetGo::Removed)]);
        assert_eq!(bench.shared.sends[1].silent.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.sends[1].sent.load(Ordering::Relaxed), 0);
        // Replaced by a new list (a takeover): superseded.
        bench.command(ToEngine::Sends(Vec::new()));
        assert!(matches!(
            bench.returned.try_recv(),
            Ok(Returned::Send {
                slot: 1,
                send: 3,
                why: LetGo::Superseded
            })
        ));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Sends(v)) if v.is_empty()));
    }

    /// A send that cuts one packet a pass, from media frame `next` on, and
    /// keeps what it cut.
    #[derive(Debug, PartialEq)]
    struct FakeSend {
        name: u8,
        outputs: Vec<u16>,
        next: i64,
        sent: u64,
        cuts: Vec<(i64, Vec<f32>)>,
    }

    impl FakeSend {
        /// Of two card outputs from `first_channel`.
        fn new(name: u8, first_channel: u16, next: i64) -> FakeSend {
            FakeSend::of(name, &[first_channel, first_channel + 1], next)
        }

        fn of(name: u8, outputs: &[u16], next: i64) -> FakeSend {
            FakeSend {
                name,
                outputs: outputs.to_vec(),
                next,
                sent: 0,
                cuts: Vec::new(),
            }
        }
    }

    impl Sending for FakeSend {
        fn send_next(&mut self, cutter: &Cutter<'_>) -> SendProgress {
            let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * self.outputs.len()];
            let mut cut = cutter.cut(&self.outputs);
            let taken = cut.fill(self.next, &model(0.0), &MEDIA, &mut samples);
            self.cuts.push((taken, samples));
            self.next += FRAMES_PER_PACKET as i64;
            self.sent += 1;
            SendProgress {
                sent: self.sent,
                late_ns: 0,
            }
        }
    }

    #[test]
    fn a_send_added_to_a_slot_leaves_the_other_sends_frames_untouched() {
        let model = model(5e-6);
        let capacity = Capacity { feeds: 0, sends: 3 };
        // Slot 1's cuts, and what came back, with the commands or without.
        let run = |commands: bool| {
            let mut bench: Bench<FakeSend> =
                Bench::on(FakeCard::new(6, 4), Clock::Fixed(model), capacity);
            bench.settle(None);
            bench.run(20, None);
            let now = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
            bench.command(ToEngine::Sends(vec![
                FakeSend::new(0, 0, now),
                FakeSend::new(1, 2, now),
            ]));
            let mut back = Vec::new();
            for ms in 0..200 {
                if commands && ms == 100 {
                    let now = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
                    bench.command(ToEngine::Send {
                        slot: 2,
                        send: FakeSend::new(2, 1, now),
                    });
                    bench.command(ToEngine::Unsend(0));
                }
                bench.run(1, None);
                bench.engine.send_all();
                while let Ok(item) = bench.returned.try_recv() {
                    back.push(item);
                }
            }
            let sends = std::mem::take(&mut bench.engine.sends);
            (sends, back)
        };
        let (plain, plain_back) = run(false);
        let (changed, back) = run(true);
        let cuts = |sends: &[Option<FakeSend>], slot: usize| {
            sends[slot].as_ref().map(|s| s.cuts.clone()).unwrap()
        };
        let slot_1 = cuts(&plain, 1);
        assert_eq!(slot_1.len(), 200);
        assert!(slot_1
            .iter()
            .all(|(_, samples)| samples.iter().all(|&s| s != 0.0)));
        assert_eq!(cuts(&changed, 1), slot_1);
        // Slot 2 sends from when it was added; slot 0 is empty.
        assert_eq!(cuts(&changed, 2).len(), 100);
        assert!(changed[0].is_none());
        assert_eq!(bench_sent(&changed), [None, Some(200), Some(100)]);
        // Each run handed back the emptied list; this one slot 0's send too,
        // with the 100 packets it had cut.
        assert!(matches!(&plain_back[..], [Returned::Sends(v)] if v.is_empty()));
        match &back[..] {
            [Returned::Sends(v), Returned::Send {
                slot: 0,
                send: old,
                why: LetGo::Removed,
            }] => {
                assert!(v.is_empty());
                assert_eq!((old.name, old.cuts.len()), (0, 100));
            }
            _ => panic!("the list, then slot 0's send"),
        }
    }

    fn bench_sent(sends: &[Option<FakeSend>]) -> Vec<Option<u64>> {
        sends.iter().map(|s| s.as_ref().map(|s| s.sent)).collect()
    }

    #[test]
    fn a_slot_past_the_capacity_is_handed_back_unused() {
        let capacity = Capacity { feeds: 1, sends: 1 };
        let mut bench: Bench<u8> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model(0.0)), capacity);
        bench.command(ToEngine::Send { slot: 1, send: 4 });
        assert!(matches!(
            bench.returned.try_recv(),
            Ok(Returned::Send {
                slot: 1,
                send: 4,
                why: LetGo::Removed
            })
        ));
        bench.command(ToEngine::Feed {
            slot: 1,
            feed: feed(0, ring(2, 4_800).1, MEDIA),
        });
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Feed(_))));
        assert!(bench.returned.try_recv().is_err());
        assert_eq!(bench.engine.sends, [None]);
        assert!(bench.engine.feeds.is_empty() && bench.engine.feed_slots.is_empty());
        // More sends than slots: the first takes the slot, the rest come back
        // in their list, and the slots' table never grows.
        bench.command(ToEngine::Sends(vec![1, 2, 3]));
        assert_eq!(bench.engine.sends, [Some(1)]);
        assert_eq!(bench.engine.sends.capacity(), 1);
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Sends(v)) if v == [2, 3]));
        assert!(bench.returned.try_recv().is_err());
    }

    /// Ticks once a millisecond for `ms` ms, each sender keeping up and
    /// the sends sending; a card gone stale is attached again, as the
    /// real-time thread does. Gives why it stopped, if it did.
    fn run_reattaching<S: Sending>(
        bench: &mut Bench<S>,
        ms: i64,
        senders: &mut [&mut Sender],
        model: &ClockModel,
    ) -> Option<Stopped> {
        for _ in 0..ms {
            bench.now += MS;
            for sender in senders.iter_mut() {
                sender.run_to(model, bench.now);
            }
            if bench.engine.tick(bench.now).is_err() {
                if let Some(stopped) = reattach_card(&mut bench.engine, &bench.shared) {
                    return Some(stopped);
                }
            }
            bench.engine.send_all();
        }
        None
    }

    /// [`run_reattaching`] until the line locks, at most 10 s.
    fn settle_reattaching<S: Sending>(
        bench: &mut Bench<S>,
        senders: &mut [&mut Sender],
        model: &ClockModel,
    ) {
        for _ in 0..10_000 {
            assert_eq!(run_reattaching(bench, 1, senders, model), None);
            if bench.shared.line_state.load(Ordering::Relaxed) == 2 {
                return;
            }
        }
        panic!("never locked");
    }

    #[test]
    fn a_card_grown_for_a_new_feed_is_reattached_and_every_feed_and_send_carries_on() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 2, sends: 1 };
        let mut bench: Bench<FakeSend> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model), capacity);
        let media_b = MediaClock {
            sample_rate: 48_000,
            offset: 50_000,
        };
        let (wa, ra) = ring(2, 48_000);
        let (wb, rb) = ring(2, 48_000);
        let mut a = Sender::new(wa, MEDIA);
        let mut b = Sender::new(wb, media_b);
        bench.shared.set_needs((5, 4));
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: feed(3, ra, MEDIA),
        });
        let now = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        bench.command(ToEngine::Send {
            slot: 0,
            send: FakeSend::new(0, 2, now),
        });
        settle_reattaching(&mut bench, &mut [&mut a], &model);

        // A feed onto inputs 7 and 8 needs a card of 8 inputs: the card
        // grows (its outputs kept), and goes stale under the thread.
        let map = [Some(6), Some(7)];
        let grown = crate::state::grow_for_feed((6, 4), &map, 256);
        assert_eq!(grown, Ok(Some((8, 4))));
        bench.engine.card.resize(8, 4);
        assert_eq!(run_reattaching(&mut bench, 1, &mut [&mut a], &model), None);
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 1);
        assert!(!bench.shared.waiting_for_card.load(Ordering::Relaxed));
        assert_eq!(bench.engine.card.channels(), (8, 4));
        bench.shared.set_needs((8, 4));
        bench.command(ToEngine::Feed {
            slot: 1,
            feed: feed(6, rb, media_b),
        });
        assert!(bench.returned.try_recv().is_err());

        // Settled again: both feeds are heard where their maps say, and
        // the send cuts the card's outputs again.
        let before = bench.engine.sends[0].as_ref().unwrap().cuts.len();
        settle_reattaching(&mut bench, &mut [&mut a, &mut b], &model);
        bench.rows();
        assert_eq!(
            run_reattaching(&mut bench, 100, &mut [&mut a, &mut b], &model),
            None
        );
        let rows = bench.rows();
        assert!(!rows.is_empty());
        for (frame, row) in rows {
            let (ts_a, ts_b) = (bench.heard(frame, MEDIA), bench.heard(frame, media_b));
            let want = [
                0.0,
                0.0,
                0.0,
                value(ts_a, 0),
                value(ts_a, 1),
                0.0,
                value(ts_b, 0),
                value(ts_b, 1),
            ];
            assert_eq!(row, want, "card frame {frame}");
        }
        let send = bench.engine.sends[0].as_ref().unwrap();
        assert!(send.cuts.len() >= before + 100);
        assert!(send.cuts[send.cuts.len() - 50..]
            .iter()
            .all(|(_, samples)| samples.iter().all(|&s| s != 0.0)));
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 1);
        assert_eq!(bench.shared.stopped(), None);
    }

    #[test]
    fn a_card_shrunk_below_the_needs_stops_the_bridge_with_the_counts() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 1, sends: 1 };
        let mut bench: Bench<FakeSend> =
            Bench::on(FakeCard::new(8, 8), Clock::Fixed(model), capacity);
        // The needs are read when the card is attached again, not fixed
        // at start: a card that still holds them carries on.
        bench.shared.set_needs((6, 4));
        bench.engine.card.resize(6, 6);
        assert_eq!(run_reattaching(&mut bench, 10, &mut [], &model), None);
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 1);
        // Below them, on either side: stopped, with the counts.
        bench.engine.card.resize(6, 2);
        let stopped = run_reattaching(&mut bench, 10, &mut [], &model);
        let resized = Stopped::Resized {
            now: (6, 2),
            needs: (6, 4),
        };
        assert_eq!(stopped, Some(resized));
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 1);
        assert!(!bench.shared.waiting_for_card.load(Ordering::Relaxed));
        assert_eq!(bench.shared.stopped(), None);
        bench.shared.note_stopped(resized);
        // What the bridge reads, and the needs changing after it stopped
        // do not change what it says.
        bench.shared.set_needs((1, 1));
        assert_eq!(bench.shared.stopped(), Some(resized));
    }

    #[test]
    fn a_card_of_another_lead_and_lag_is_written_read_and_sent_by_them() {
        // A card whose inputs are written 480 frames ahead of its present
        // and whose outputs are read 240 behind it (a card one 240-frame
        // cycle behind): the least receive delay is its lead and two
        // packets, 480 + 96 = 576 frames, and a packet carries output its
        // lag and two packets, 240 + 96 = 336 frames, before its timestamp.
        // (On the Mac's card, 144 + 96 = 240 and 48 + 96 = 144.)
        let model = model(10e-6);
        let capacity = Capacity { feeds: 1, sends: 1 };
        let mut bench: Bench = Bench::on(
            FakeCard::with_delays(6, 4, 480, 240),
            Clock::Fixed(model),
            capacity,
        );
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        // A feed that asks to be read nearer than the card allows.
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: InputFeed::span(0, 2, reader, MEDIA, 0),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.run(50, Some((&mut sender, &model)));
        bench.engine.card.take_writes();
        bench.engine.card.take_reads();
        bench.run(1, Some((&mut sender, &model)));
        let present = bench.engine.card.frame_at(bench.now).floor() as u64;
        let writes = bench.engine.card.take_writes();
        let (first, samples) = writes.last().unwrap();
        assert_eq!(first + (samples.len() / 6) as u64, present + 480);
        let (first, frames) = *bench.engine.card.take_reads().last().unwrap();
        assert_eq!(first + frames as u64, present - 240);
        // Heard 576 frames behind the stream's timestamps.
        for (first, samples) in &writes {
            for (i, row) in samples.as_chunks::<6>().0.iter().enumerate() {
                let card_frame = *first + i as u64;
                let media_frame = bench.engine.line.media_frame(card_frame as i64).unwrap();
                let ts = MEDIA.timestamp(media_frame).wrapping_sub(624);
                let want = [value(ts, 0), value(ts, 1), 0.0, 0.0, 0.0, 0.0];
                assert_eq!(*row, want, "card frame {card_frame}");
            }
        }
        // The packet whose last frame is now carries output from 336
        // frames before its timestamp.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let mut cut = bench.engine.cut(&[1, 2], &bench.shared.sends[0]);
        let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
        assert_eq!(taken, frame - 336);
        let card_frame = bench.engine.line.card_frame(taken).unwrap() as u64;
        for (i, row) in samples.as_chunks::<2>().0.iter().enumerate() {
            let f = card_frame + i as u64;
            assert_eq!(*row, [output(f, 1), output(f, 2)], "card frame {f}");
        }
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_lead_and_lag_are_taken_afresh_when_the_card_is_attached_again() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 0, sends: 1 };
        let mut bench: Bench<FakeSend> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model), capacity);
        let edges = |bench: &mut Bench<FakeSend>| {
            bench.engine.card.take_writes();
            bench.engine.card.take_reads();
            assert_eq!(run_reattaching(bench, 1, &mut [], &model), None);
            let present = bench.engine.card.frame_at(bench.now).floor() as u64;
            let (first, samples) = bench.engine.card.take_writes().pop().unwrap();
            let (read, frames) = bench.engine.card.take_reads().pop().unwrap();
            (
                first + (samples.len() / 6) as u64 - present,
                present - (read + frames as u64),
            )
        };
        settle_reattaching(&mut bench, &mut [], &model);
        assert_eq!(edges(&mut bench), (144, 48));
        // Attached again with another lead and lag.
        bench.engine.card.state.borrow_mut().delays_after = Some((480, 240));
        bench.engine.card.resize(6, 4);
        // The tick that finds it stale attaches it again; then it settles.
        assert_eq!(run_reattaching(&mut bench, 1, &mut [], &model), None);
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 1);
        assert_eq!(run_reattaching(&mut bench, 1, &mut [], &model), None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 1);
        settle_reattaching(&mut bench, &mut [], &model);
        assert_eq!(edges(&mut bench), (480, 240));
    }

    #[test]
    fn the_card_is_called_once_on_every_tick_whatever_the_clock() {
        const N: u64 = 250;
        // No clock.
        let mut bench = Bench::new(Clock::None, 0, 0);
        bench.run(N as i64, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 0);
        assert_eq!(bench.engine.card.ticks(), N);
        // A clock, still settling (that takes more than a second).
        let mut bench = Bench::new(Clock::Fixed(model(0.0)), 0, 0);
        bench.run(N as i64, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 1);
        assert_eq!(bench.engine.card.ticks(), N);
        // Locked.
        bench.settle(None);
        let before = bench.engine.card.ticks();
        bench.run(N as i64, None);
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.engine.card.ticks() - before, N);
        // Stale: every tick fails, and each still calls the card first.
        bench.engine.card.resize(6, 4);
        let before = bench.engine.card.ticks();
        for _ in 0..N {
            bench.now += MS;
            assert_eq!(bench.engine.tick(bench.now), Err(Stale));
        }
        assert_eq!(bench.engine.card.ticks() - before, N);
    }

    #[test]
    fn a_send_carries_any_card_outputs_in_the_order_it_names() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut bench: Bench<FakeSend> =
            Bench::on(FakeCard::new(6, 16), Clock::Fixed(model), capacity);
        bench.settle(None);
        bench.run(20, None);
        let now = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        bench.command(ToEngine::Sends(vec![
            FakeSend::of(0, &[0, 4, 8], now),
            FakeSend::of(1, &[1, 0], now),
        ]));
        for _ in 0..10 {
            bench.run(1, None);
            bench.engine.send_all();
        }
        // Stream channel k carries card output outputs[k].
        for (slot, outputs) in [(0, &[0u16, 4, 8][..]), (1, &[1, 0][..])] {
            let send = bench.engine.sends[slot].as_ref().unwrap();
            assert_eq!(send.cuts.len(), 10);
            for (taken, samples) in &send.cuts {
                let card_frame = bench.engine.line.card_frame(*taken).unwrap() as u64;
                let rows = samples.chunks_exact(outputs.len());
                assert_eq!(rows.len(), FRAMES_PER_PACKET as usize);
                for (i, row) in rows.enumerate() {
                    let f = card_frame + i as u64;
                    let want: Vec<f32> = outputs.iter().map(|&o| output(f, o as usize)).collect();
                    assert_eq!(row, want, "slot {slot}, card frame {f}");
                }
            }
            assert_eq!(bench.shared.sends[slot].silent.load(Ordering::Relaxed), 0);
        }
    }

    /// The engine writes and reads as wide as the card, at any count up to
    /// the most it was built for, and its buffers are sized for that most:
    /// what the Mac's engine does at its 256 an engine built for 8 does at 8.
    #[test]
    fn the_engine_writes_and_reads_as_wide_as_the_card_up_to_the_most_it_was_built_for() {
        for (most, card) in [(MAC_MOST, MAC_MOST), (8, 8), (8, 6)] {
            let model = model(0.0);
            let mut bench: Bench = Bench::on_most(
                FakeCard::new(card, card),
                Clock::Fixed(model),
                Capacity::default(),
                most,
            );
            for buffer in [
                &bench.engine.block,
                &bench.engine.scratch,
                &bench.engine.out,
            ] {
                assert_eq!(buffer.len(), MAX_BLOCK * most, "{most} {card}");
            }
            assert_eq!(bench.engine.history.max_channels(), most);
            bench.settle(None);
            bench.engine.card.take_writes();
            bench.engine.card.take_reads();
            bench.engine.card.take_read_samples();
            bench.run(20, None);
            let writes = bench.engine.card.take_writes();
            assert!(!writes.is_empty(), "{most} {card}");
            for pair in writes.windows(2) {
                let ((first, samples), (next, _)) = (&pair[0], &pair[1]);
                assert_eq!(samples.len() % card, 0, "{most} {card}");
                assert_eq!(
                    first + (samples.len() / card) as u64,
                    *next,
                    "{most} {card}"
                );
            }
            let reads = bench.engine.card.take_reads();
            let samples = bench.engine.card.take_read_samples();
            assert!(reads.len() > 1, "{most} {card}");
            for (pair, &len) in reads.windows(2).zip(&samples) {
                assert_eq!(len % card, 0, "{most} {card}");
                assert_eq!(pair[0].0 + (len / card) as u64, pair[1].0, "{most} {card}");
            }
        }
    }

    #[test]
    fn an_engine_is_not_built_on_a_card_wider_than_it_handles() {
        for (most, (inputs, outputs)) in [(MAC_MOST, (MAC_MOST + 2, 2)), (8, (10, 8)), (8, (8, 10))]
        {
            let shared = Arc::new(Shared::new(Capacity::default()));
            let built: Result<Engine<FakeCard>, Stopped> = Engine::new(
                FakeCard::new(inputs, outputs),
                Clock::None,
                Capacity::default(),
                shared,
                most,
            );
            let now = (inputs, outputs);
            assert_eq!(built.err(), Some(Stopped::TooWide { now, most }));
        }
    }

    #[test]
    fn a_card_attached_again_wider_than_the_engine_handles_stops_the_bridge() {
        let model = model(0.0);
        let capacity = Capacity { feeds: 1, sends: 1 };
        let mut bench: Bench<FakeSend> =
            Bench::on_most(FakeCard::new(8, 8), Clock::Fixed(model), capacity, 8);
        bench.shared.set_needs((2, 2));
        bench.engine.card.resize(8, 10);
        let stopped = run_reattaching(&mut bench, 10, &mut [], &model);
        let too_wide = Stopped::TooWide {
            now: (8, 10),
            most: 8,
        };
        assert_eq!(stopped, Some(too_wide));
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 0);
        assert!(!bench.shared.waiting_for_card.load(Ordering::Relaxed));
        bench.shared.note_stopped(too_wide);
        assert_eq!(bench.shared.stopped(), Some(too_wide));
    }

    #[test]
    fn a_card_wider_than_the_engine_that_never_went_stale_is_taken_as_stale() {
        // Its counts grew without a Stale: the engine writes and reads
        // nothing it has no room for, and attaches again instead.
        let model = model(0.0);
        let mut bench: Bench = Bench::on_most(
            FakeCard::new(8, 8),
            Clock::Fixed(model),
            Capacity::default(),
            8,
        );
        bench.settle(None);
        bench.engine.card.take_writes();
        bench.engine.card.take_reads();
        bench.engine.card.state.borrow_mut().channels = (10, 8);
        bench.now += MS;
        assert_eq!(bench.engine.tick(bench.now), Err(Stale));
        assert!(bench.engine.card.take_writes().is_empty());
        bench.engine.card.state.borrow_mut().channels = (8, 10);
        bench.now += MS;
        assert_eq!(bench.engine.tick(bench.now), Err(Stale));
        assert!(bench.engine.card.take_reads().is_empty());
    }

    /// A test's clock that tells the run loop to stop at its `passes`th wait.
    struct StopAfter {
        clock: Cell<i64>,
        waits: Cell<u32>,
        passes: u32,
        shared: Arc<Shared>,
    }

    impl Pace for StopAfter {
        fn now(&self) -> i64 {
            self.clock.get()
        }
        fn sleep_until(&self, at: i64) {
            self.clock.set(self.clock.get().max(at));
            self.waits.set(self.waits.get() + 1);
            if self.waits.get() >= self.passes {
                self.shared.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn the_run_loop_shows_the_cards_health_and_channels_each_pass() {
        let capacity = Capacity::new(1, 1).unwrap();
        let shared = Arc::new(Shared::new(capacity));
        let card = FakeCard::new(6, 4);
        card.set_health(CardHealth::new(17, true));
        let engine: Engine<_, SendSlot> =
            Engine::new(card, Clock::None, capacity, shared.clone(), MAC_MOST).unwrap();
        let (_to_engine, commands) = sync_channel(4);
        let (back, _returned) = sync_channel(16);
        let mut back = HandBack::new(back, capacity);
        let time = StopAfter {
            clock: Cell::new(START),
            waits: Cell::new(0),
            passes: 5,
            shared: shared.clone(),
        };
        let engine = run_engine_on(engine, Vec::new(), &commands, &mut back, &time);
        assert_eq!(engine.card.ticks(), 5);
        assert_eq!(shared.input_missing.load(Ordering::Relaxed), 17);
        assert!(shared.card_idle.load(Ordering::Relaxed));
        assert_eq!(shared.channels(), (6, 4));
        assert_eq!(shared.stopped(), None);
        // A healthy card, on the next run, is shown so.
        engine.card.set_health(CardHealth::new(0, false));
        shared.stop.store(false, Ordering::Relaxed);
        time.waits.set(0);
        let (_to_engine, commands) = sync_channel(4);
        let (back, _returned) = sync_channel(16);
        let mut back = HandBack::new(back, capacity);
        let engine = run_engine_on(engine, Vec::new(), &commands, &mut back, &time);
        assert_eq!(engine.card.ticks(), 10);
        assert_eq!(shared.input_missing.load(Ordering::Relaxed), 0);
        assert!(!shared.card_idle.load(Ordering::Relaxed));
    }

    #[test]
    fn the_run_loop_shows_whether_the_card_is_driven_and_its_unfinished_cycles() {
        let capacity = Capacity::new(1, 1).unwrap();
        let shared = Arc::new(Shared::new(capacity));
        // Nothing has been read yet: driven, nothing unfinished.
        assert!(shared.card_driven.load(Ordering::Relaxed));
        assert_eq!(shared.card_unfinished.load(Ordering::Relaxed), 0);
        let card = FakeCard::new(6, 4);
        card.set_health(
            CardHealth::new(5, false)
                .with_driven(false)
                .with_unfinished(9),
        );
        let engine: Engine<_, SendSlot> =
            Engine::new(card, Clock::None, capacity, shared.clone(), MAC_MOST).unwrap();
        let (_to_engine, commands) = sync_channel(4);
        let (back, _returned) = sync_channel(16);
        let mut back = HandBack::new(back, capacity);
        let time = StopAfter {
            clock: Cell::new(START),
            waits: Cell::new(0),
            passes: 3,
            shared: shared.clone(),
        };
        let engine = run_engine_on(engine, Vec::new(), &commands, &mut back, &time);
        assert!(!shared.card_driven.load(Ordering::Relaxed));
        assert_eq!(shared.card_unfinished.load(Ordering::Relaxed), 9);
        assert_eq!(shared.input_missing.load(Ordering::Relaxed), 5);
        // Driven again.
        engine
            .card
            .set_health(CardHealth::new(5, false).with_unfinished(9));
        shared.stop.store(false, Ordering::Relaxed);
        time.waits.set(0);
        let (_to_engine, commands) = sync_channel(4);
        let (back, _returned) = sync_channel(16);
        let mut back = HandBack::new(back, capacity);
        run_engine_on(engine, Vec::new(), &commands, &mut back, &time);
        assert!(shared.card_driven.load(Ordering::Relaxed));
    }

    #[test]
    fn a_new_timing_epoch_takes_the_lead_and_lag_afresh_without_a_resync_or_a_reattach() {
        let model = model(10e-6);
        let capacity = Capacity { feeds: 1, sends: 1 };
        let mut bench: Bench = Bench::on(FakeCard::new(6, 4), Clock::Fixed(model), capacity);
        let (writer, reader) = ring(2, 48_000);
        let mut sender = Sender::new(writer, MEDIA);
        // A feed that asks to be read nearer than the card allows: it is
        // read at the card's least delay: its lead, a packet and 2 ms.
        bench.command(ToEngine::Feed {
            slot: 0,
            feed: InputFeed::span(0, 2, reader, MEDIA, 0),
        });
        bench.settle(Some((&mut sender, &model)));
        bench.run(50, Some((&mut sender, &model)));
        // The input written up to, and the output read up to, from the
        // card's present, after one pass.
        let edges = |bench: &mut Bench, sender: &mut Sender| {
            bench.engine.card.take_writes();
            bench.engine.card.take_reads();
            bench.run(1, Some((sender, &model)));
            let present = bench.engine.card.frame_at(bench.now).floor() as u64;
            let (first, samples) = bench.engine.card.take_writes().pop().unwrap();
            let (read, frames) = bench.engine.card.take_reads().pop().unwrap();
            (
                first + (samples.len() / 6) as u64 - present,
                present - (read + frames as u64),
            )
        };
        assert_eq!(edges(&mut bench, &mut sender), (144, 48));
        // Lead and lag that change with no new epoch are not read on a tick.
        bench.engine.card.state.borrow_mut().delays = (480, 240);
        assert_eq!(edges(&mut bench, &mut sender), (144, 48));
        bench.engine.card.state.borrow_mut().delays = (144, 48);

        // A longer cycle: a new epoch, read in the next pass. The line
        // stays locked, the card is not attached again, and no frame is
        // written twice.
        bench.run(1, Some((&mut sender, &model)));
        let written = assert_forward(&bench.engine.card.take_writes(), 6, None);
        bench.engine.card.retime(480, 240);
        bench.run(1, Some((&mut sender, &model)));
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.output_lag.load(Ordering::Relaxed), 240);
        let writes = bench.engine.card.take_writes();
        assert_forward(&writes, 6, Some(written));
        assert_eq!(edges(&mut bench, &mut sender), (480, 240));
        // Heard at the new least delay, 480 + 48 + 96 frames behind.
        bench.run(20, Some((&mut sender, &model)));
        for (first, samples) in &bench.engine.card.take_writes() {
            for (i, row) in samples.as_chunks::<6>().0.iter().enumerate() {
                let card_frame = *first + i as u64;
                let media_frame = bench.engine.line.media_frame(card_frame as i64).unwrap();
                let ts = MEDIA.timestamp(media_frame).wrapping_sub(624);
                let want = [value(ts, 0), value(ts, 1), 0.0, 0.0, 0.0, 0.0];
                assert_eq!(*row, want, "card frame {card_frame}");
            }
        }
        // A packet carries the card's output from the new lag and two
        // packets before its timestamp, exactly.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let silent = bench.shared.sends[0].silent.load(Ordering::Relaxed);
        let mut cut = bench.engine.cut(&[1, 2], &bench.shared.sends[0]);
        let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
        assert_eq!(taken, frame - 336);
        let card_frame = bench.engine.line.card_frame(taken).unwrap() as u64;
        for (i, row) in samples.as_chunks::<2>().0.iter().enumerate() {
            let f = card_frame + i as u64;
            assert_eq!(*row, [output(f, 1), output(f, 2)], "card frame {f}");
        }
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), silent);

        // Back to the shorter cycle: taken in the next pass, nothing
        // written twice, still locked.
        bench.run(1, Some((&mut sender, &model)));
        let written = assert_forward(&bench.engine.card.take_writes(), 6, None);
        bench.engine.card.retime(144, 48);
        bench.run(1, Some((&mut sender, &model)));
        assert_forward(&bench.engine.card.take_writes(), 6, Some(written));
        bench.run(10, Some((&mut sender, &model)));
        assert_eq!(edges(&mut bench, &mut sender), (144, 48));
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 0);
        assert_eq!(bench.shared.output_lag.load(Ordering::Relaxed), 48);
    }

    #[test]
    fn a_card_attached_again_has_its_timing_epoch_taken_with_its_lead_and_lag() {
        // An epoch that changed with a reattach is not a second change.
        let model = model(0.0);
        let capacity = Capacity { feeds: 0, sends: 1 };
        let mut bench: Bench<FakeSend> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model), capacity);
        settle_reattaching(&mut bench, &mut [], &model);
        bench.engine.card.retime(480, 240);
        bench.engine.card.resize(6, 4);
        assert_eq!(run_reattaching(&mut bench, 1, &mut [], &model), None);
        assert_eq!(bench.shared.reattaches.load(Ordering::Relaxed), 1);
        assert_eq!(bench.engine.timing_epoch, 1);
        assert_eq!(
            (bench.engine.input_lead, bench.engine.output_lag),
            (480, 240)
        );
    }

    /// A test's clock: sleeping moves it on.
    struct FakeTime(Rc<Cell<i64>>);

    impl Pace for FakeTime {
        fn now(&self) -> i64 {
            self.0.get()
        }
        fn sleep_until(&self, at: i64) {
            self.0.set(self.0.get().max(at));
        }
    }

    /// A send timed as the library's `SendSession` times one, on a test's
    /// clock: its first packet is the one from the packet boundary after the
    /// time it is first asked for, sent once that packet's last frame is
    /// due; each later one a packet on. Asking for a packet not yet due waits
    /// (moves the clock on) until it is.
    struct TimedSend {
        clock: Rc<Cell<i64>>,
        model: ClockModel,
        outputs: Vec<u16>,
        /// The first frame of its next packet, once its first was timed.
        frame: Option<i64>,
        sent: u64,
        /// Each packet sent: (when it left, its first frame, its stamp).
        packets: Vec<(i64, i64, i64)>,
        /// Each packet cut on the real-time thread: its stamp and samples.
        cuts: Vec<(i64, Vec<f32>)>,
    }

    impl TimedSend {
        fn new(clock: &Rc<Cell<i64>>, model: ClockModel, outputs: &[u16]) -> TimedSend {
            TimedSend {
                clock: clock.clone(),
                model,
                outputs: outputs.to_vec(),
                frame: None,
                sent: 0,
                packets: Vec::new(),
                cuts: Vec::new(),
            }
        }

        /// When the packet from `frame` is due.
        fn due(&self, frame: i64) -> i64 {
            self.model
                .local_ns(MEDIA.ptp_ns(frame + FRAMES_PER_PACKET as i64))
        }

        /// The first frame of the first packet, asked for at `now`.
        fn first(&self, now: i64) -> i64 {
            let frame = MEDIA.frame(self.model.ptp_ns(now));
            let packet = FRAMES_PER_PACKET as i64;
            frame - frame.rem_euclid(packet) + packet
        }

        /// Primed off the real-time thread at the clock's time, stamped
        /// `send_behind` frames back; gives when that is done (its first
        /// packet sent), the time from which it can be handed over.
        fn primed(mut self, send_behind: i64) -> (TimedSend, i64) {
            self.prime(send_behind);
            let first = self.frame.unwrap() - FRAMES_PER_PACKET as i64;
            let done = self.due(first);
            (self, done)
        }
    }

    impl Sending for TimedSend {
        fn send_next(&mut self, cutter: &Cutter<'_>) -> SendProgress {
            let now = self.clock.get();
            let frame = match self.frame {
                Some(frame) => frame,
                None => self.first(now),
            };
            let due = self.due(frame);
            if due > now {
                self.clock.set(due);
            }
            let left = self.clock.get();
            let mut samples = vec![0.0f32; FRAMES_PER_PACKET as usize * self.outputs.len()];
            let stamp = cutter
                .cut(&self.outputs)
                .fill(frame, &self.model, &MEDIA, &mut samples);
            self.frame = Some(frame + FRAMES_PER_PACKET as i64);
            self.sent += 1;
            self.packets.push((left, frame, stamp));
            self.cuts.push((stamp, samples));
            SendProgress {
                sent: self.sent,
                late_ns: left - due,
            }
        }
    }

    impl Prime for TimedSend {
        /// As `SendSlot`'s: its first packet, on the main thread, whose
        /// wait does not hold the real-time thread's clock.
        fn prime(&mut self, send_behind: i64) {
            let first = self.first(self.clock.get());
            self.frame = Some(first + FRAMES_PER_PACKET as i64);
            self.sent += 1;
            self.packets
                .push((self.due(first), first, first - send_behind));
        }
    }

    /// A send whose interface is away (or not) as the test says.
    struct AwaySend {
        away: Rc<Cell<(bool, u64)>>,
        sent: u64,
    }

    impl Sending for AwaySend {
        fn send_next(&mut self, _: &Cutter<'_>) -> SendProgress {
            self.sent += 1;
            SendProgress {
                sent: self.sent,
                late_ns: 0,
            }
        }

        fn interface_away(&self) -> (bool, u64) {
            self.away.get()
        }
    }

    #[test]
    fn a_sends_interface_away_and_its_packets_not_sent_meanwhile_are_shown_each_pass() {
        let capacity = Capacity { feeds: 0, sends: 2 };
        let mut bench: Bench<AwaySend> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model(0.0)), capacity);
        let away = Rc::new(Cell::new((false, 0)));
        let send = AwaySend {
            away: away.clone(),
            sent: 0,
        };
        bench.command(ToEngine::Send { slot: 1, send });
        let shown = |bench: &Bench<AwaySend>| {
            let counters = &bench.shared.sends[1];
            (
                counters.away.load(Ordering::Relaxed),
                counters.away_packets.load(Ordering::Relaxed),
            )
        };
        bench.engine.send_all();
        assert_eq!(shown(&bench), (false, 0));
        away.set((true, 2));
        bench.engine.send_all();
        assert_eq!(shown(&bench), (true, 2));
        away.set((false, 5));
        bench.engine.send_all();
        assert_eq!(shown(&bench), (false, 5));
    }

    /// A send that sends nothing while its interface is away (its packets
    /// fail; the library paces and tries each one) and sends again once
    /// it is back, as the library's `SendSession` does; counts its calls.
    struct FailingWhileAway {
        away: Rc<Cell<bool>>,
        calls: Rc<Cell<u64>>,
        sent: u64,
        not_sent: u64,
    }

    impl Sending for FailingWhileAway {
        fn send_next(&mut self, _: &Cutter<'_>) -> SendProgress {
            self.calls.set(self.calls.get() + 1);
            if self.away.get() {
                self.not_sent += 1;
            } else {
                self.sent += 1;
            }
            SendProgress {
                sent: self.sent,
                late_ns: 0,
            }
        }

        fn interface_away(&self) -> (bool, u64) {
            (self.away.get(), self.not_sent)
        }
    }

    /// The card's send after an adapter pull on a Mac whose card follows
    /// PTP (this machine the grandmaster): nothing in the engine parks a
    /// send whose interface is away. It is called every pass, as a send
    /// that is not away is (no hold, no wait for a resync: those are for
    /// a sleep, [`Sending::held`]), and its count moves again at the first
    /// pass after the interface is back.
    #[test]
    fn a_send_whose_interface_is_away_is_tried_every_pass_and_counts_again_once_back() {
        let capacity = Capacity { feeds: 0, sends: 1 };
        let mut bench: Bench<FailingWhileAway> =
            Bench::on(FakeCard::new(6, 4), Clock::Fixed(model(0.0)), capacity);
        let away = Rc::new(Cell::new(false));
        let calls = Rc::new(Cell::new(0));
        let send = FailingWhileAway {
            away: away.clone(),
            calls: calls.clone(),
            sent: 0,
            not_sent: 0,
        };
        bench.command(ToEngine::Send { slot: 0, send });
        let sent = |bench: &Bench<FailingWhileAway>| {
            let counters = &bench.shared.sends[0];
            (
                counters.sent.load(Ordering::Relaxed),
                counters.away.load(Ordering::Relaxed),
            )
        };
        for _ in 0..10 {
            bench.engine.send_all();
        }
        assert_eq!(sent(&bench), (10, false));
        // Away for 15 s of passes: tried each pass, nothing sent.
        away.set(true);
        for _ in 0..15_000 {
            bench.engine.send_all();
        }
        assert_eq!(calls.get(), 15_010);
        assert_eq!(sent(&bench), (10, true));
        // Back: sending again at the next pass, and every pass after.
        away.set(false);
        bench.engine.send_all();
        assert_eq!(sent(&bench), (11, false));
        for _ in 0..999 {
            bench.engine.send_all();
        }
        assert_eq!(sent(&bench), (1_010, false));
    }

    /// A send timed by PTP as the library's `SendSession` is after a sleep
    /// of the machine, on a test's clock: a call after a sleep it has not
    /// yet acted on holds while the clock is not back (waits a packet's
    /// time, sends nothing), and once it is back is timed afresh (a
    /// re-anchor: no wait, no packet); otherwise each call sends a packet
    /// on 1 ms boundaries, waiting until it is due. A first packet (at the
    /// start, after a re-anchor) is the one from the boundary after the
    /// time it is asked for, due a packet after that boundary, as the
    /// library times it: so sends timed afresh one after another in a pass
    /// each wait up to 2 ms.
    struct HoldingSend {
        clock: Rc<Cell<i64>>,
        /// The process's record of sleeps, and whether the clock is back.
        sleeps: Rc<Cell<u64>>,
        back: Rc<Cell<bool>>,
        seen: u64,
        acting: bool,
        held: u64,
        reanchors: u64,
        due: Option<i64>,
        sent: u64,
    }

    impl HoldingSend {
        fn new(clock: &Rc<Cell<i64>>, sleeps: &Rc<Cell<u64>>, back: &Rc<Cell<bool>>) -> Self {
            HoldingSend {
                clock: clock.clone(),
                sleeps: sleeps.clone(),
                back: back.clone(),
                seen: sleeps.get(),
                acting: false,
                held: 0,
                reanchors: 0,
                due: None,
                sent: 0,
            }
        }
    }

    impl Sending for HoldingSend {
        fn send_next(&mut self, _: &Cutter<'_>) -> SendProgress {
            let nothing = |sent| SendProgress { sent, late_ns: 0 };
            if self.sleeps.get() > self.seen {
                self.seen = self.sleeps.get();
                self.acting = true;
            }
            if self.acting {
                if !self.back.get() {
                    self.clock.set(self.clock.get() + PACKET_NS);
                    self.held += 1;
                    return nothing(self.sent);
                }
                self.acting = false;
                self.reanchors += 1;
                self.due = None;
                return nothing(self.sent);
            }
            let now = self.clock.get();
            let due = self
                .due
                .unwrap_or(now - now.rem_euclid(PACKET_NS) + 2 * PACKET_NS);
            self.clock.set(now.max(due));
            self.due = Some(due + PACKET_NS);
            self.sent += 1;
            SendProgress {
                sent: self.sent,
                late_ns: self.clock.get() - due,
            }
        }

        fn held(&self) -> u64 {
            self.held
        }
    }

    #[test]
    fn sends_that_hold_after_a_sleep_cost_a_pass_one_wait_and_resume_once_the_clock_is_back() {
        const SENDS: usize = 8;
        let before = model(0.0);
        let source = Settable::new(before);
        let capacity = Capacity {
            feeds: 0,
            sends: SENDS,
        };
        let mut bench: Bench<HoldingSend> =
            Bench::on(FakeCard::new(6, 4), Clock::Source(source.clone()), capacity);
        bench.settle(None);
        let clock = Rc::new(Cell::new(bench.now));
        let sleeps = Rc::new(Cell::new(0));
        let back = Rc::new(Cell::new(true));
        for slot in 0..SENDS {
            let send = HoldingSend::new(&clock, &sleeps, &back);
            bench.command(ToEngine::Send { slot, send });
        }
        let time = FakeTime(clock.clone());
        let mut next_tick = clock.get() + TICK_NS;
        let mut passes = |bench: &mut Bench<HoldingSend>, n: usize| {
            bench.engine.card.state.borrow_mut().tick_times.clear();
            for _ in 0..n {
                pace_and_tick(&mut bench.engine, &time, &mut next_tick).unwrap();
            }
            let times = std::mem::take(&mut bench.engine.card.state.borrow_mut().tick_times);
            let gaps: Vec<i64> = times.windows(2).map(|w| (w[1] - w[0]) as i64).collect();
            gaps.into_iter().max().unwrap()
        };
        let sent = |bench: &Bench<HoldingSend>| -> Vec<u64> {
            bench
                .engine
                .sends
                .iter()
                .flatten()
                .map(|s| s.sent)
                .collect()
        };
        // Running (once the sends' first packets, timed one after another,
        // are behind): a pass a millisecond, every send a packet each.
        passes(&mut bench, 50);
        let from = sent(&bench);
        assert_eq!(passes(&mut bench, 50), TICK_NS);
        for (now, then) in sent(&bench).iter().zip(&from) {
            assert_eq!(*now, then + 50);
        }
        let resyncs = bench.shared.resyncs.load(Ordering::Relaxed);
        // The machine slept; the PTP service has no time yet; every send
        // holds. Each pass still takes a millisecond, not eight.
        sleeps.set(1);
        back.set(false);
        bench.engine.sleep_for_test(SLEPT);
        source.gives(None);
        let held_from = sent(&bench);
        assert_eq!(passes(&mut bench, 400), TICK_NS);
        assert_eq!(sent(&bench), held_from);
        // Asked in turn: each send held about as often as the others.
        let held: Vec<u64> = bench
            .engine
            .sends
            .iter()
            .flatten()
            .map(|s| s.held)
            .collect();
        assert!(held.iter().all(|&n| n == 50), "{held:?}");
        // The clock is back: every send is timed afresh, once, and sends
        // again; the engine takes the new time with the one resync the
        // sleep cost. Timed afresh, the sends' first packets are waited for
        // one after another, in one pass (up to 2 ms a send, the library's
        // first packet), as after a stall; then a pass a millisecond.
        back.set(true);
        let after = ClockModel {
            local_ref: clock.get(),
            ptp_ref: before.ptp_ns(clock.get()) + SLEPT,
            drift: before.drift,
        };
        source.gives(Some(after));
        assert!(passes(&mut bench, 3) <= 2 * PACKET_NS * SENDS as i64);
        assert_eq!(passes(&mut bench, 100), TICK_NS);
        for send in bench.engine.sends.iter().flatten() {
            assert_eq!(send.reanchors, 1);
        }
        let resumed = sent(&bench);
        for (now, then) in resumed.iter().zip(&held_from) {
            assert!(*now >= then + 100, "{resumed:?} from {held_from:?}");
        }
        for _ in 0..100 {
            if bench.shared.line_state.load(Ordering::Relaxed) == 2 {
                break;
            }
            assert_eq!(passes(&mut bench, 100), TICK_NS);
        }
        assert_eq!(bench.shared.line_state.load(Ordering::Relaxed), 2);
        assert_eq!(bench.shared.resyncs.load(Ordering::Relaxed), resyncs + 1);
    }

    /// The card, a feed on inputs 1-2 and a test's clock, paced as the
    /// real-time loop paces it.
    struct Paced {
        bench: Bench<TimedSend>,
        model: ClockModel,
        sender: Sender,
        clock: Rc<Cell<i64>>,
        next_tick: i64,
    }

    impl Paced {
        /// Locked, the feed heard, no send yet.
        fn new() -> Paced {
            Paced::on(FakeCard::new(6, 4))
        }

        /// As [`Paced::new`], on `card`.
        fn on(card: FakeCard) -> Paced {
            let model = model(0.0);
            let capacity = Capacity { feeds: 1, sends: 3 };
            let mut bench: Bench<TimedSend> = Bench::on(card, Clock::Fixed(model), capacity);
            let (writer, reader) = ring(2, 48_000);
            let mut sender = Sender::new(writer, MEDIA);
            bench.command(ToEngine::Feed {
                slot: 0,
                feed: feed(0, reader, MEDIA),
            });
            bench.settle(Some((&mut sender, &model)));
            bench.run(20, Some((&mut sender, &model)));
            bench.engine.card.take_writes();
            bench.engine.card.state.borrow_mut().tick_times.clear();
            let clock = Rc::new(Cell::new(bench.now));
            let next_tick = bench.now + TICK_NS;
            Paced {
                bench,
                model,
                sender,
                clock,
                next_tick,
            }
        }

        fn send(&self, outputs: &[u16]) -> TimedSend {
            TimedSend::new(&self.clock, self.model, outputs)
        }

        /// One pass of the real-time loop, the stream keeping up.
        fn pass(&mut self) {
            self.sender.run_to(&self.model, self.clock.get());
            let time = FakeTime(self.clock.clone());
            pace_and_tick(&mut self.bench.engine, &time, &mut self.next_tick).unwrap();
        }

        fn passes(&mut self, n: usize) {
            for _ in 0..n {
                self.pass();
            }
        }

        /// Passes until the clock has reached `at`.
        fn until(&mut self, at: i64) {
            while self.clock.get() < at {
                self.pass();
            }
        }

        /// A send primed now (as the main thread primes it), handed over
        /// `passes_after` passes after its first packet has gone (0: at
        /// once, before the next pass begins).
        fn add_primed(&mut self, slot: usize, send: TimedSend, passes_after: usize) {
            let behind = send_behind(self.bench.engine.output_lag, CardFormat::DEFAULT);
            let (send, done) = send.primed(behind);
            self.until(done);
            self.passes(passes_after);
            self.bench.command(ToEngine::Send { slot, send });
        }

        /// The packets send `slot` has sent: (when it left, its first
        /// frame, its stamp).
        fn packets(&self, slot: usize) -> &[(i64, i64, i64)] {
            &self.bench.engine.sends[slot].as_ref().unwrap().packets
        }

        /// The gaps between the engine's ticks since last asked.
        fn tick_gaps(&self) -> Vec<i64> {
            let times = std::mem::take(&mut self.bench.engine.card.state.borrow_mut().tick_times);
            times
                .windows(2)
                .map(|w| w[1] as i64 - w[0] as i64)
                .collect()
        }

        /// Every frame written since last asked, each exactly once and none
        /// missed; the feed heard on inputs 1-2 in each. Gives how many.
        fn written_whole(&self) -> usize {
            let rows = self.bench.rows();
            for pair in rows.windows(2) {
                assert_eq!(
                    pair[1].0,
                    pair[0].0 + 1,
                    "a hole or a frame again after {}",
                    pair[0].0
                );
            }
            for (frame, row) in &rows {
                let ts = self.bench.heard(*frame, MEDIA);
                assert_eq!(row[..2], [value(ts, 0), value(ts, 1)], "card frame {frame}");
            }
            rows.len()
        }
    }

    /// A card that writes its own outputs on a thread of its own, as the
    /// Windows card does: lead 240, lag 192, and a wait of `wait` frames
    /// past the lag for its writes; a send of outputs 0-1 on it, primed.
    fn writing_card(wait: u32) -> Paced {
        let card = FakeCard::with_delays(6, 4, 240, 192).with_wait(wait);
        let mut p = Paced::on(card);
        let a = p.send(&[0, 1]);
        p.add_primed(0, a, 0);
        p
    }

    impl Paced {
        /// Passes until the clock has moved on `ns`, the card having
        /// written its outputs up to `trail` frames before its present
        /// frame at the start of each (None: it writes nothing more).
        fn writing_for(&mut self, ns: i64, trail: Option<u64>) {
            let end = self.clock.get() + ns;
            while self.clock.get() < end {
                if let Some(trail) = trail {
                    let present = self.bench.engine.card.frame_at(self.clock.get()) as u64;
                    self.bench.engine.card.write_to(present - trail);
                }
                self.pass();
            }
        }

        /// The packets of send 0 from the `from`th on: (how late it left,
        /// whether any sample was silence).
        fn sent_from(&self, from: usize) -> Vec<(i64, bool)> {
            let send = self.bench.engine.sends[0].as_ref().unwrap();
            // The primed packet has no cut.
            send.packets[1..]
                .iter()
                .zip(&send.cuts)
                .skip(from)
                .map(|(&(left, frame, _), (_, samples))| {
                    let due = self
                        .model
                        .local_ns(MEDIA.ptp_ns(frame + FRAMES_PER_PACKET as i64));
                    (left - due, samples.contains(&0.0))
                })
                .collect()
        }

        fn cuts(&self) -> usize {
            self.bench.engine.sends[0].as_ref().unwrap().cuts.len()
        }

        /// Whether each packet of send 0 from the `from`th on carries the
        /// card's output (`output`) of the frames its stamp names, on
        /// outputs 0 and 1.
        fn carries_its_stamped_frames(&self, from: usize) -> bool {
            let send = self.bench.engine.sends[0].as_ref().unwrap();
            send.cuts[from..].iter().all(|(stamp, samples)| {
                let Some(card) = self.bench.engine.line.card_frame(*stamp) else {
                    return false;
                };
                samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .enumerate()
                    .all(|(i, row)| {
                        let at = (card + i as i64) as u64;
                        *row == [output(at, 0), output(at, 1)]
                    })
            })
        }
    }

    /// How late the wait can make a packet: the wait reaches 480 frames
    /// behind the card's present, and a packet is due once its last frame
    /// is 288 behind, so (480 - 288) frames, 4 ms at 48 kHz, and the passes
    /// that see the frames come and send the packets (two packets' time).
    const MOST_PUT_OFF_NS: i64 = 4 * MS + 2 * PACKET_NS;

    #[test]
    fn a_card_whose_output_writes_stall_within_its_wait_sends_them_late_not_silent() {
        let mut p = writing_card(288);
        p.writing_for(100 * MS, Some(60));
        let from = p.cuts();
        // The card's writes stop for 6 ms (288 frames): with the 60 they
        // trailed by and up to a pass more, past the lag of 192 but within
        // the lag and the wait (480).
        p.writing_for(6 * MS, None);
        p.writing_for(100 * MS, Some(60));
        let sent = p.sent_from(from);
        assert!(sent.len() >= 100, "{}", sent.len());
        assert!(
            sent.iter().all(|&(_, silent)| !silent),
            "a packet with silence"
        );
        // Each carries the frames its stamp names, late or not.
        assert!(p.carries_its_stamped_frames(from));
        let late = sent.iter().map(|&(late, _)| late).max().unwrap();
        assert!((MS..=MOST_PUT_OFF_NS).contains(&late), "latest {late} ns");
        // On time again once the card has caught up.
        assert!(sent[sent.len() - 50..]
            .iter()
            .all(|&(late, _)| late < PACKET_NS));
        // Stamped the lag and the margin back, throughout.
        let send = p.bench.engine.sends[0].as_ref().unwrap();
        assert!(send
            .packets
            .iter()
            .all(|&(_, frame, stamp)| frame - stamp == 192 + 96));
        let shared = &p.bench.shared;
        assert!(shared.output_short.load(Ordering::Relaxed) > 0);
        let most = shared.output_short_most.load(Ordering::Relaxed);
        assert!(most > 0 && most <= 288, "{most}");
        // One packet put off (the ones after it wait in its catch-up).
        assert_eq!(shared.sends_put_off.load(Ordering::Relaxed), 1);
        assert_eq!(shared.output_waits_given_up.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn with_no_wait_the_same_stall_sends_silence_on_time() {
        // The engine before the wait: what the card has not written by the
        // lag is read once, as silence.
        let mut p = writing_card(0);
        p.writing_for(100 * MS, Some(60));
        let from = p.cuts();
        p.writing_for(6 * MS, None);
        p.writing_for(100 * MS, Some(60));
        let sent = p.sent_from(from);
        assert!(sent.iter().any(|&(_, silent)| silent));
        assert!(sent.iter().all(|&(late, _)| late < PACKET_NS));
        assert_eq!(p.bench.shared.sends_put_off.load(Ordering::Relaxed), 0);
        assert_eq!(p.bench.shared.output_short.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_card_that_stops_writing_its_outputs_is_waited_for_no_longer_than_its_wait() {
        // No program plays into the card any more: its writes stop for
        // good. The sends wait the wait once, then go on time, silent.
        let mut p = writing_card(288);
        p.writing_for(100 * MS, Some(60));
        let from = p.cuts();
        p.writing_for(200 * MS, None);
        let sent = p.sent_from(from);
        // The whole wait, once: near the bound, not past it.
        let late = sent.iter().map(|&(late, _)| late).max().unwrap();
        assert!(
            (3 * MS..=MOST_PUT_OFF_NS).contains(&late),
            "latest {late} ns"
        );
        let last = &sent[sent.len() - 100..];
        assert!(last
            .iter()
            .all(|&(late, silent)| late < PACKET_NS && silent));
        assert!(p.bench.shared.output_short_most.load(Ordering::Relaxed) <= 288);
    }

    #[test]
    fn a_head_that_moves_on_but_trails_past_the_lag_for_long_is_waited_for_not_given_up() {
        // The card writes on every pass but 300 frames behind its present
        // frame for 30 ms (past the lag of 192, within the reach of 480):
        // every read stops short for far longer than the 7 ms time bound,
        // but the head moves, so nothing is given up and nothing is silent.
        let mut p = writing_card(288);
        p.writing_for(100 * MS, Some(60));
        let from = p.cuts();
        p.writing_for(30 * MS, Some(300));
        p.writing_for(100 * MS, Some(60));
        let shared = &p.bench.shared;
        assert!(shared.output_short.load(Ordering::Relaxed) >= 30);
        assert_eq!(shared.output_waits_given_up.load(Ordering::Relaxed), 0);
        let sent = p.sent_from(from);
        assert!(
            sent.iter().all(|&(_, silent)| !silent),
            "a packet with silence"
        );
        assert!(p.carries_its_stamped_frames(from));
        let late = sent.iter().map(|&(late, _)| late).max().unwrap();
        assert!(late <= MOST_PUT_OFF_NS, "latest {late} ns");
    }

    #[test]
    fn a_card_whose_frame_stops_while_its_writes_are_short_is_waited_for_no_longer_than_the_wait_takes(
    ) {
        // The card's frame stops moving with its writes short of the lag:
        // in card frames the wait never runs out, so it is bounded in local
        // time (288 frames at 48 kHz and a pass, 7 ms), then the sends go
        // on, counted.
        let mut p = writing_card(288);
        p.writing_for(100 * MS, Some(60));
        // The writes stall; 4 ms in, the reads stop short and the send is
        // put off; then the card's frame stops too.
        p.writing_for(4 * MS, None);
        assert!(p.bench.engine.out_short > 0);
        let put_off = p.bench.shared.sends_put_off.load(Ordering::Relaxed);
        assert_eq!(put_off, 1);
        p.bench.engine.card.freeze(p.clock.get());
        let before = p.cuts();
        p.writing_for(50 * MS, None);
        let shared = &p.bench.shared;
        assert_eq!(shared.output_waits_given_up.load(Ordering::Relaxed), 1);
        assert_eq!(p.bench.engine.out_short, 0);
        // Put off for at most the 7 ms, then a packet each millisecond.
        assert!(p.cuts() - before >= 40, "{} sent", p.cuts() - before);
    }

    #[test]
    fn a_send_handed_over_unprimed_holds_a_pass_three_milliseconds_and_the_inputs_lose_them() {
        // The cause of the hole the live run found: a send's first packet
        // comes due at the end of the packet after the one under way.
        let mut p = Paced::new();
        let a = p.send(&[0, 1]);
        p.add_primed(0, a, 0);
        p.passes(50);
        p.tick_gaps();
        p.passes(5);
        p.written_whole();
        let end = p.bench.engine.next_in.unwrap();
        let b = p.send(&[2, 3]);
        p.bench.command(ToEngine::Send { slot: 1, send: b });
        p.passes(1);
        // A waits to its packet's time, 1 ms; then B's first packet is the
        // one from the next boundary, due 2 ms after that.
        let gaps = p.tick_gaps();
        assert_eq!(gaps[gaps.len() - 1], 3 * MS, "{gaps:?}");
        assert!(gaps[..gaps.len() - 1].iter().all(|&g| g == MS));
        // 3 ms is the card's whole input lead (144 frames): the pass finds
        // the card at the frame it had written to, and begins again a
        // packet past it, so that packet (48 frames) is never written; the
        // rest of the lead is, in this pass.
        let rows = p.bench.rows();
        assert!(!rows.is_empty(), "nothing written in the 3 ms pass");
        assert_eq!(rows[0].0, end + 48);
        assert_eq!(p.bench.engine.next_in, Some(end + 144));
        p.passes(5);
        assert_eq!(p.bench.rows()[0].0, end + 144);
        let gaps = p.tick_gaps();
        assert!(gaps.iter().all(|&g| g == MS), "{gaps:?}");
    }

    #[test]
    fn a_primed_send_added_while_a_feed_and_a_send_run_moves_no_tick_and_leaves_no_hole() {
        let mut p = Paced::new();
        let a = p.send(&[0, 1]);
        p.add_primed(0, a, 0);
        p.passes(50);
        p.tick_gaps();
        let frames = p.written_whole();
        assert!(frames > 2_000, "{frames}");
        let end = p.bench.engine.next_in.unwrap();
        // B is primed and handed over while A and the feed run, a pass
        // after its prime (handed over at once, before the next pass, it
        // could not show a send left behind).
        let b = p.send(&[2, 3]);
        p.add_primed(1, b, 1);
        p.passes(50);
        let gaps = p.tick_gaps();
        assert!(gaps.iter().all(|&g| g == MS), "{gaps:?}");
        let rows = p.bench.rows();
        assert_eq!(rows[0].0, end);
        for pair in rows.windows(2) {
            assert_eq!(pair[1].0, pair[0].0 + 1);
        }
        // Both send a packet a pass, on time.
        let sends = &p.bench.engine.sends;
        let a_sent = sends[0].as_ref().unwrap().sent;
        let b_sent = sends[1].as_ref().unwrap().sent;
        assert!(a_sent > 100 && b_sent >= 50, "{a_sent} {b_sent}");
        let due = |send: &TimedSend| send.due(send.frame.unwrap() - FRAMES_PER_PACKET as i64);
        let now = p.clock.get();
        assert_eq!(due(sends[0].as_ref().unwrap()), now);
        assert_eq!(due(sends[1].as_ref().unwrap()), now);
    }

    #[test]
    fn a_send_removed_moves_no_tick_and_leaves_no_hole() {
        let mut p = Paced::new();
        let (a, b) = (p.send(&[0, 1]), p.send(&[2, 3]));
        p.add_primed(0, a, 0);
        p.add_primed(1, b, 0);
        p.passes(50);
        p.tick_gaps();
        p.written_whole();
        let end = p.bench.engine.next_in.unwrap();
        // One of two, then the last: the loop goes back to its own
        // millisecond.
        p.bench.command(ToEngine::Unsend(1));
        p.passes(50);
        let gaps = p.tick_gaps();
        assert!(gaps.iter().all(|&g| g == MS), "{gaps:?}");
        p.bench.command(ToEngine::Unsend(0));
        p.passes(50);
        let gaps = p.tick_gaps();
        assert!(gaps.iter().all(|&g| (0..=MS).contains(&g)), "{gaps:?}");
        let rows = p.bench.rows();
        assert_eq!(rows[0].0, end);
        for pair in rows.windows(2) {
            assert_eq!(pair[1].0, pair[0].0 + 1);
        }
        assert!(matches!(
            p.bench.returned.try_recv(),
            Ok(Returned::Send { slot: 1, .. })
        ));
        assert!(matches!(
            p.bench.returned.try_recv(),
            Ok(Returned::Send { slot: 0, .. })
        ));
    }

    #[test]
    fn the_first_send_takes_the_pace_from_the_loop_without_a_late_tick_or_a_hole() {
        // With no send the loop keeps its own millisecond; the first send
        // added, primed, paces it from then on.
        let mut p = Paced::new();
        p.passes(50);
        let gaps = p.tick_gaps();
        assert!(gaps.iter().all(|&g| g == MS), "{gaps:?}");
        p.written_whole();
        let end = p.bench.engine.next_in.unwrap();
        // Primed half way between two of the loop's own ticks.
        p.clock.set(p.clock.get() + MS / 2);
        let a = p.send(&[0, 1]);
        p.add_primed(0, a, 0);
        p.passes(50);
        let gaps = p.tick_gaps();
        assert!(gaps.iter().all(|&g| (0..=MS).contains(&g)), "{gaps:?}");
        let rows = p.bench.rows();
        assert_eq!(rows[0].0, end);
        for pair in rows.windows(2) {
            assert_eq!(pair[1].0, pair[0].0 + 1);
        }
        assert!(p.bench.engine.sends[0].as_ref().unwrap().sent >= 50);
    }
    #[test]
    fn a_primed_send_handed_over_passes_after_its_prime_sends_with_the_running_send() {
        // The main thread primes a send, then hands it over; the real-time
        // thread may take it a pass or more later. In a slot above a
        // running send (which paces the pass) it starts that many packets
        // behind, and catches up in a pass or two without holding one. In
        // a slot below it, it sends first in the pass, so is never behind.
        for (late, a_slot, b_slot) in [(1, 0, 1), (2, 0, 1), (5, 0, 1), (1, 1, 0), (5, 1, 0)] {
            let mut p = Paced::new();
            let a = p.send(&[0, 1]);
            p.add_primed(a_slot, a, 0);
            p.passes(50);
            p.tick_gaps();
            p.written_whole();
            let b = p.send(&[2, 3]);
            p.add_primed(b_slot, b, late);
            let handed = p.packets(a_slot).len();
            p.passes(20);
            let gaps = p.tick_gaps();
            assert!(gaps.iter().all(|&g| g == MS), "{late}: {gaps:?}");
            p.written_whole();
            let (a, b) = (p.packets(a_slot), p.packets(b_slot));
            let packet = FRAMES_PER_PACKET as i64;
            // B's packets, its primed one first, follow one another: each a
            // packet on, and stamped a packet on (no step at the start).
            for pair in b.windows(2) {
                assert_eq!(pair[1].1, pair[0].1 + packet, "{late}: {b:?}");
                assert_eq!(pair[1].2, pair[0].2 + packet, "{late}: {b:?}");
            }
            // Each packet is stamped as A's of the same frame, and none
            // leaves before it is due.
            let due = |frame: i64| p.bench.engine.sends[a_slot].as_ref().unwrap().due(frame);
            for &(left, frame, stamp) in b {
                assert!(left >= due(frame), "{late}: frame {frame} early");
                if let Some(&(_, _, a_stamp)) = a.iter().find(|x| x.1 == frame) {
                    assert_eq!(stamp, a_stamp, "{late}: frame {frame}");
                }
            }
            // By the pass the catching up allows, and from then on, each of
            // A's packets has B's of the same frame leaving with it; never
            // more than MOST_CATCH_UP beyond one in a pass.
            let passes: Vec<i64> = a[handed..].iter().map(|x| x.0).collect();
            let on_time_from = late.div_ceil(MOST_CATCH_UP) - 1;
            // (A's packet of the last pass, from a slot below B's, has B's
            // in the next pass, which leaves at the same moment.)
            let last = passes.len() - usize::from(b_slot < a_slot);
            for (pass, &at) in passes[..last].iter().enumerate() {
                let in_pass = b.iter().filter(|x| x.0 == at).count();
                assert!(
                    in_pass <= MOST_CATCH_UP + 1,
                    "{late}: {in_pass} at pass {pass}"
                );
                if pass < on_time_from {
                    continue;
                }
                let a_frame = a.iter().find(|x| x.0 == at).unwrap().1;
                let with = b.iter().find(|x| x.1 == a_frame);
                assert_eq!(with.map(|x| x.0), Some(at), "{late}: pass {pass}: {b:?}");
            }
            // B's last packet left when due, and B is no further from A
            // than the order of the slots in the pass makes it: none above
            // A's last, one below it.
            let (left, frame, _) = *b.last().unwrap();
            assert_eq!(left, due(frame), "{late}");
            let behind = a.last().unwrap().1 - frame;
            let order = if b_slot > a_slot { 0 } else { packet };
            assert_eq!(behind, order, "{late} {b_slot}");
        }
    }

    #[test]
    fn a_primed_send_on_loopback_sends_one_packet_and_the_next_follows_it_without_a_step() {
        use anyway_stream::send_session::SendConfig;
        use std::io::ErrorKind;
        use std::net::{Ipv4Addr, UdpSocket};
        // The interface `ANYWAY_STREAM_TEST_INTERFACE` names, as the library's
        // own socket tests take it; else loopback.
        let lo = match crate::env_alias::var("ANYWAY_STREAM_TEST_INTERFACE") {
            Ok(text) => text.parse::<Ipv4Addr>().unwrap_or_else(|_| {
                panic!("ANYWAY_STREAM_TEST_INTERFACE must be an IPv4 address, not {text:?}")
            }),
            Err(_) => Ipv4Addr::LOCALHOST,
        };
        let group = Ipv4Addr::new(239, 69, 0, 1);
        let receiver = net::open_receiver(group, 0, lo, true).unwrap();
        let port = receiver.local_addr().unwrap().port();
        let mut config = SendConfig::new("Prime check", 2);
        config.destination = Some(group);
        config.port = port;
        let session = SendSession::open(
            lo,
            config,
            None,
            ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
        )
        .unwrap();
        let mut slot = SendSlot::new(session, vec![0, 1].into());
        let behind = send_behind(48, CardFormat::DEFAULT);
        // (sequence, timestamp) of the next packet; none within 10 ms.
        let read = |socket: &UdpSocket| {
            let mut buf = [0u8; 1500];
            match socket.recv(&mut buf) {
                Ok(n) => {
                    assert!(n > 12, "{n}");
                    let sequence = u16::from_be_bytes([buf[2], buf[3]]);
                    let stamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    Some((sequence, stamp))
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
                Err(e) => panic!("{e}"),
            }
        };
        receiver
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        slot.prime(behind);
        let first = read(&receiver).expect("the primed packet");
        assert_eq!(read(&receiver), None, "one packet only");
        // The next, as the real-time thread sends it: cut from the card's
        // history (silence, the line not locked), stamped send_behind back.
        let (line, history) = (Line::new(), OutputHistory::new(MAC_MOST));
        let counters = SendCounters::default();
        let cutter = Cutter {
            line: &line,
            history: &history,
            send_behind: behind,
            counters: &counters,
        };
        let progress = slot.send_next(&cutter);
        assert_eq!(progress.sent, 2);
        let second = read(&receiver).expect("the next packet");
        assert_eq!(second.0, first.0.wrapping_add(1));
        assert_eq!(second.1, first.1.wrapping_add(FRAMES_PER_PACKET));
    }
    #[test]
    fn a_loop_stalled_five_milliseconds_sends_only_the_cards_audio_after_it() {
        // The whole loop runs late (a stall): the first send of the pass is
        // late too, but the card's output was last read before the stall.
        // A send catches up only as far as that history holds, so every
        // packet carries what the card played and none is sent silent.
        for sends in [1, 2] {
            let mut p = Paced::new();
            for slot in 0..sends {
                let first = 2 * slot as u16;
                let send = p.send(&[first, first + 1]);
                p.add_primed(slot, send, 0);
            }
            p.passes(50);
            let silent = |p: &Paced, slot: usize| {
                p.bench.engine.shared.sends[slot]
                    .silent
                    .load(Ordering::Relaxed)
            };
            let before: Vec<u64> = (0..sends).map(|slot| silent(&p, slot)).collect();
            let counts: Vec<usize> = (0..sends).map(|slot| p.packets(slot).len()).collect();
            p.clock.set(p.clock.get() + 5 * MS);
            // Each send's packets in each pass after the stall.
            let mut per_pass = vec![Vec::new(); sends];
            for _ in 0..20 {
                let had: Vec<usize> = (0..sends).map(|slot| p.packets(slot).len()).collect();
                p.pass();
                for slot in 0..sends {
                    per_pass[slot].push(p.packets(slot).len() - had[slot]);
                }
            }
            for slot in 0..sends {
                assert_eq!(silent(&p, slot), before[slot], "{sends} sends, slot {slot}");
                let send = p.bench.engine.sends[slot].as_ref().unwrap();
                let cuts = &send.cuts[counts[slot] - 1..];
                for (stamp, samples) in cuts {
                    let card = p.bench.engine.line.card_frame(*stamp).unwrap() as u64;
                    for (i, row) in samples.chunks_exact(send.outputs.len()).enumerate() {
                        for (k, sample) in row.iter().enumerate() {
                            let channel = send.outputs[k] as usize;
                            assert_eq!(*sample, output(card + i as u64, channel), "{sends} {slot}");
                        }
                    }
                }
                // One packet a pass after the stall, as before the catching
                // up existed: a stalled loop's history holds no packet more.
                // After a 5 ms stall, packets due 1 to 5 ms ago are owed.
                // Before the catching up existed a send sent one a pass
                // ([1, 1, 1, 1, 1, ...], the passes not waiting until it
                // was back on time). Now it sends what the history holds as
                // well: in the first pass the late packet and the one after
                // it (cut 144 frames back, inside what the tick before the
                // stall read); after that pass's tick, the other three; then
                // one a pass, on time.
                let (first, rest) = per_pass[slot].split_at(2);
                assert_eq!(first, [2, 3], "{sends} {slot}: {:?}", per_pass[slot]);
                assert!(rest.iter().all(|&n| n == 1), "{sends} {slot}: {rest:?}");
                let (left, frame, _) = *p.packets(slot).last().unwrap();
                assert_eq!(left, send.due(frame), "{sends} {slot}: back on time");
            }
            let gaps = p.tick_gaps();
            assert!(!gaps.is_empty());
        }
    }

    #[test]
    fn a_card_taken_is_told_with_its_owner_where_the_card_knew_it() {
        for pid in [Some(4242), Some(0), None] {
            let shared = Shared::new(Capacity::default());
            shared.note_stopped(Stopped::Busy { pid });
            assert_eq!(shared.stopped(), Some(Stopped::Busy { pid }));
        }
    }
}
