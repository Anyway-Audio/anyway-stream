// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso card`: owns the Paradiso sound card on macOS and runs AES67
//! receives onto its inputs and sends from its outputs at once, with the
//! card following the network's clock.
//!
//! Two threads. A real-time thread owns the card, the [`Line`], the input
//! feeds, the output history and the send sessions: each millisecond it
//! publishes the card's clock, writes the inputs, reads the outputs and
//! sends the packets ([`Engine`], [`run_engine`]). The main thread looks for
//! streams, starts and stops the receive sessions, watches the PTP lock and
//! prints ([`main_thread`]). They talk through two bounded queues,
//! `std::sync::mpsc::sync_channel` used only with `try_send` and
//! `try_recv`: its slots are allocated when it is made, and with no thread
//! ever blocked on it neither call takes a lock. Both are sized from the
//! mapping ([`queue_sizes`]). What the main thread cannot send yet waits in
//! its [`Outbox`], in order, and is never dropped. What the real-time thread
//! cannot hand back yet waits in its [`HandBack`], which has room for all
//! that one command can hand back; the real-time thread takes no command
//! while it holds anything, so it never has to drop (free) an item itself.
//! A feed's ring reader is made on the main thread; feeds, clocks and sends
//! the real-time thread lets go of are sent back to be dropped there.
//! Counters go the other way through atomics ([`Shared`]).
//!
//! The engine's own work allocates nothing and takes no lock, and reads the
//! card's time with the layout's real-time read, which gives up after a few
//! tries rather than spin ([`RtCard`]). The exception, on this thread: the
//! send sessions it drives are the library's, used as `paradiso send` uses
//! them, and are not so strict: [`SendSession::send_next`] takes the PTP
//! service's lock about once a second (to follow a change of grandmaster),
//! and allocates for each SAP announcement it sends, for the first packet of
//! each session, and when a change of grandmaster rebuilds the stream's
//! description.

mod main_thread;

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::Display;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use paradiso::browse::{Browser, Lookup};
use paradiso::clock::{ClockModel, ClockSource, MediaClock};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::sdp::StreamInfo;
use paradiso::ptp_service::{PtpOptions, PtpService};
use paradiso::receive_session::{Health, ReceiveOptions, ReceiveSession, Timing};
use paradiso::receiver::ReceiverStats;
use paradiso::send_session::{PacketSource, SendConfig, SendSession};
use paradiso_card::control;
use paradiso_card::{
    AttachError, Card, CardTime, ClockTarget, Reconfigured, DEFAULT_INPUT_LEAD, DEFAULT_OUTPUT_LAG,
};

use crate::card_report::{
    status_line, stopped_words, CardLine, ClockLine, StreamLine, StreamState,
};
use crate::mapping::{self, Mapping, Range};
use main_thread::{noisy_sends_note, Main, Network, Receive, Session, Superseded};
use paradiso_card_bridge::line::{
    assemble_inputs, CardIo, InputFeed, Line, LineState, OutputHistory, Stale,
};
use paradiso_card_bridge::rules::{
    after_reattach, card_idle, settle_why, AfterStale, CardClock, Reattached, SettleTimer, Stopped,
};

/// A packet carries card output this many frames behind the card frame of
/// its timestamp: the output lag and two packets, so the history was read
/// that far a tick before.
pub const SEND_BEHIND: i64 = DEFAULT_OUTPUT_LAG as i64 + 96;
/// The least delay a receive is read at: the card's input lead and two
/// packets.
const LEAST_DELAY: u32 = DEFAULT_INPUT_LEAD as u32 + 96;
/// How often the real-time thread runs when no send times it.
const TICK_NS: i64 = 1_000_000;
/// Most frames one write to or read from the card covers.
const MAX_BLOCK: usize = 960;
/// A stretch longer than this (a second) is skipped, not caught up.
const SKIP_GAP: u64 = 48_000;
/// The most channels the card has, each way.
const MAX_CHANNELS: usize = 256;
/// The card settling longer than this is worth saying why.
const LONG_SETTLE_NS: i64 = 10_000_000_000;

/// The room in the queue to the real-time thread, and in the one back. The
/// first holds a takeover (a clock, the sends, a feed for every receive)
/// with room to spare. The second holds what the real-time thread usually
/// hands back between two of the main thread's drains: two queues' worth of
/// commands each handing back one item, and a new clock handing back every
/// feed on the card. Should it fill all the same (the main thread stalled),
/// the real-time thread keeps what it cannot hand back and takes no command
/// until it has (see [`HandBack`]).
pub fn queue_sizes(receives: usize) -> (usize, usize) {
    let commands = 2 * receives + 8;
    (commands, 2 * commands + receives + 8)
}

/// Commands for the real-time thread the queue has no room for yet: sent
/// on later passes, in order, and never dropped.
pub struct Outbox<S = SendSlot> {
    pending: VecDeque<ToEngine<S>>,
}

impl<S> Outbox<S> {
    pub fn new() -> Outbox<S> {
        Outbox {
            pending: VecDeque::new(),
        }
    }

    pub fn push(&mut self, command: ToEngine<S>) {
        self.pending.push_back(command);
    }

    /// Sends what the queue has room for, oldest first.
    pub fn flush(&mut self, to: &SyncSender<ToEngine<S>>) {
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
/// How long the card may take to change its size at start.
const RESIZE_NS: i64 = 5_000_000_000;

/// What the command was given.
pub struct CardArgs {
    pub file: Option<PathBuf>,
    pub receives: Vec<String>,
    pub sends: Vec<String>,
    pub inputs: Option<u32>,
    pub outputs: Option<u32>,
    pub free_run: bool,
    pub stream_clock: bool,
    pub hold_delay: bool,
    pub link_offset_ms: Option<f64>,
    pub seconds: Option<u64>,
}

// ------------------------------------------------------------ the host clock

/// The Mach timebase (numerator, denominator: ns = ticks * numer / denom),
/// read once on the main thread before the real-time thread starts.
static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_absolute_time() -> u64;
}

fn timebase() -> (u32, u32) {
    *TIMEBASE.get_or_init(|| {
        let mut tb = Timebase { numer: 0, denom: 0 };
        // SAFETY: writes one Timebase.
        let status = unsafe { mach_timebase_info(&mut tb) };
        if status != 0 || tb.numer == 0 || tb.denom == 0 {
            (1, 1)
        } else {
            (tb.numer, tb.denom)
        }
    })
}

/// Host ticks (`mach_absolute_time`) for a time of [`net::local_now_ns`].
///
/// On macOS that clock is `CLOCK_UPTIME_RAW`, which the system documents as
/// `mach_absolute_time` converted by the timebase: one counter, stopping in sleep
/// alike, so the conversion is exact (to a tick) with no offset to sample.
fn ns_to_ticks(ns: i64, (numer, denom): (u32, u32)) -> u64 {
    let ticks = (ns.max(0) as i128 * denom as i128 + numer as i128 / 2) / numer as i128;
    ticks as u64
}

/// The card on the real-time thread. Its time is read with the layout's
/// real-time read, which gives up after a few tries while the plug-in is
/// writing it rather than spin; a read that gave up is taken as the last
/// good one, whose line the card runs on until the next. (A give-up read
/// as all zeros would put the card at frame 0 and unlock the line.)
pub struct RtCard {
    card: Card,
    last: Cell<CardTime>,
}

impl RtCard {
    /// Off the real-time thread: reads the card's time the patient way.
    pub fn new(card: Card) -> RtCard {
        let last = Cell::new(card.time());
        RtCard { card, last }
    }

    /// The card's latest zero timestamp, or the last good one.
    fn time(&self) -> CardTime {
        latest_time(self.card.time_rt(), &self.last)
    }

    /// After a reattach, off the real-time thread: the time afresh.
    fn reread(&self) {
        self.last.set(self.card.time());
    }
}

/// The time read if it was, else the last good one; keeps the latest good.
fn latest_time(read: Option<CardTime>, last: &Cell<CardTime>) -> CardTime {
    if let Some(time) = read {
        last.set(time);
    }
    last.get()
}

/// The card's frame at a local time on the line of zero timestamp `time`,
/// at the host ticks of that time.
fn frame_on(time: CardTime, local_ns: i64) -> f64 {
    if time.ticks_per_frame.is_finite() && time.ticks_per_frame > 0.0 {
        time.frame_at(ns_to_ticks(local_ns, timebase()))
    } else {
        // No zero timestamp yet: the card stands at its frame.
        time.frame as f64
    }
}

/// The card, as the bridge sees it.
impl CardIo for RtCard {
    fn channels(&self) -> (usize, usize) {
        Card::channels(&self.card)
    }

    fn frame_at(&self, local_ns: i64) -> f64 {
        frame_on(self.time(), local_ns)
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.card.publish_target(ClockTarget {
            host_ticks: ns_to_ticks(local_ns, timebase()),
            frame,
            ratio,
        });
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        Card::write_input(&self.card, frame, samples).map_err(|Reconfigured| Stale)
    }

    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        Card::read_output(&self.card, frame, out).map_err(|Reconfigured| Stale)
    }
}

// ------------------------------------------------------- the real-time side

/// What times the card, on the real-time thread.
pub enum Clock {
    /// No clock: the card is left on this Mac's clock and inputs are silent.
    None,
    /// A model that never changes: this Mac's own clock.
    Fixed(ClockModel),
    /// The PTP service or a stream's own clock. A lock that is lost holds
    /// the last model.
    Source(Arc<dyn ClockSource>),
    /// The last model of a clock that went away, held.
    Held,
}

/// From the main thread to the real-time one. `S` is a send (a type of
/// the tests' own there).
pub enum ToEngine<S = SendSlot> {
    /// Put this feed on the card for receive `slot` (replacing any it had).
    Feed { slot: usize, feed: InputFeed },
    /// Take receive `slot`'s feed off the card.
    Unfeed(usize),
    /// Follow this clock from now on. Unless it is `Held` the card settles
    /// again (one resync) and every feed is taken off.
    Clock(Clock),
    /// Send these from now on; the ones sent until now are handed back to
    /// be withdrawn. An empty list stops sending.
    Sends(Vec<S>),
}

/// What the real-time thread hands back to be dropped off it. Only the
/// sends are looked at (see [`Main::take_back`]); the rest is carried only so
/// the main thread frees it.
#[allow(dead_code)]
pub enum Returned<S = SendSlot> {
    Feed(InputFeed),
    Clock(Clock),
    Sends(Vec<S>),
}

/// The real-time thread's end of the queue back: what the queue has no
/// room for is kept, in order, and handed back on later passes, never
/// dropped here. Its room is allocated when it is made: enough for all
/// that one command hands back (the old clock and every feed on the card),
/// and the engine takes a command only while it keeps nothing
/// ([`HandBack::ready`]), so keeping never allocates.
pub struct HandBack<S = SendSlot> {
    back: SyncSender<Returned<S>>,
    kept: VecDeque<Returned<S>>,
}

impl<S> HandBack<S> {
    pub fn new(back: SyncSender<Returned<S>>, receives: usize) -> HandBack<S> {
        HandBack {
            back,
            kept: VecDeque::with_capacity(receives + 2),
        }
    }

    /// Hands `item` back, or keeps it when the queue is full (or gone).
    pub fn give(&mut self, item: Returned<S>) {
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
    pub fn ready(&mut self) -> bool {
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
pub struct SendCounters {
    pub sent: AtomicU64,
    /// The loudest sample since the main thread last took it, as f32 bits.
    pub peak: AtomicU32,
    /// Packets sent without (all of) the card's audio, in all: while the
    /// card settles, or cut before the card's output was read.
    pub silent: AtomicU64,
}

/// What the real-time thread tells the main thread.
pub struct Shared {
    /// 0 no clock, 1 settling, 2 locked.
    pub line_state: AtomicU8,
    pub resyncs: AtomicU64,
    pub input_missing: AtomicU64,
    /// The least input lead, in frames, since the main thread last took it;
    /// i64::MAX when nothing was written.
    pub lead_min: AtomicI64,
    pub too_wide: AtomicU64,
    pub waiting_for_card: AtomicBool,
    /// The card's clock is not moving: on a plug-in without the idle ticker,
    /// no program is using it (see [`card_idle`]).
    pub card_idle: AtomicBool,
    /// Each receive's loudest sample put on the card, as f32 bits.
    pub receive_peaks: Vec<AtomicU32>,
    pub sends: Vec<SendCounters>,
    pub realtime_refused: AtomicBool,
    /// Set by the main thread: stop.
    pub stop: AtomicBool,
    /// Why the real-time thread stopped by itself: 0 it did not, 1 busy,
    /// 2 resized.
    pub stopped: AtomicU8,
    pub stopped_pid: AtomicU32,
    /// (inputs << 32 | outputs) of a card resized under the command.
    pub stopped_counts: AtomicU64,
}

impl Shared {
    pub fn new(receives: usize, sends: usize) -> Shared {
        Shared {
            line_state: AtomicU8::new(0),
            resyncs: AtomicU64::new(0),
            input_missing: AtomicU64::new(0),
            lead_min: AtomicI64::new(i64::MAX),
            too_wide: AtomicU64::new(0),
            waiting_for_card: AtomicBool::new(false),
            card_idle: AtomicBool::new(false),
            receive_peaks: (0..receives).map(|_| AtomicU32::new(0)).collect(),
            sends: (0..sends).map(|_| SendCounters::default()).collect(),
            realtime_refused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            stopped: AtomicU8::new(0),
            stopped_pid: AtomicU32::new(0),
            stopped_counts: AtomicU64::new(0),
        }
    }

    /// Why the real-time thread stopped by itself, if it did.
    fn stopped(&self, needs: (u32, u32)) -> Option<Stopped> {
        match self.stopped.load(Ordering::Acquire) {
            1 => Some(Stopped::Busy(self.stopped_pid.load(Ordering::Relaxed))),
            2 => {
                let counts = self.stopped_counts.load(Ordering::Relaxed);
                Some(Stopped::Resized {
                    now: ((counts >> 32) as usize, (counts & 0xffff_ffff) as usize),
                    needs,
                })
            }
            _ => None,
        }
    }

    fn note_stopped(&self, stopped: Stopped) {
        match stopped {
            Stopped::Busy(pid) => {
                self.stopped_pid.store(pid, Ordering::Relaxed);
                self.stopped.store(1, Ordering::Release);
            }
            Stopped::Resized { now, .. } => {
                let counts = ((now.0 as u64) << 32) | now.1 as u64;
                self.stopped_counts.store(counts, Ordering::Relaxed);
                self.stopped.store(2, Ordering::Release);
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

fn take_peak(peak: &AtomicU32) -> f32 {
    f32::from_bits(peak.swap(0, Ordering::Relaxed))
}

/// Everything the real-time thread does to the card. Its memory is
/// allocated in [`Engine::new`]; after that nothing it does allocates, locks,
/// formats or prints. (The send sessions beside it are the library's: see
/// the module's comment.)
pub struct Engine<C: CardIo> {
    card: C,
    line: Line,
    clock: Clock,
    /// The latest model the clock gave.
    held: Option<ClockModel>,
    /// The feeds on the card, and the receive slot of each.
    feeds: Vec<InputFeed>,
    feed_slots: Vec<usize>,
    history: OutputHistory,
    /// The next card input frame to write: frames before it were written on
    /// this attachment, and are never written again.
    next_in: Option<u64>,
    /// The next card output frame to read.
    next_out: Option<u64>,
    block: Vec<f32>,
    scratch: Vec<f32>,
    out: Vec<f32>,
    shared: Arc<Shared>,
}

impl<C: CardIo> Engine<C> {
    pub fn new(card: C, clock: Clock, receives: usize, shared: Arc<Shared>) -> Engine<C> {
        Engine {
            card,
            line: Line::new(),
            clock,
            held: None,
            feeds: Vec::with_capacity(receives),
            feed_slots: Vec::with_capacity(receives),
            history: OutputHistory::new(MAX_CHANNELS),
            next_in: None,
            next_out: None,
            block: vec![0.0; MAX_BLOCK * MAX_CHANNELS],
            scratch: vec![0.0; MAX_BLOCK * MAX_CHANNELS],
            out: vec![0.0; MAX_BLOCK * MAX_CHANNELS],
            shared,
        }
    }

    /// Carries out one command from the main thread. It hands back at most
    /// the old clock and every feed on the card: no more than a
    /// [`HandBack`] made for this many receives can keep.
    pub fn command<S>(&mut self, command: ToEngine<S>, back: &mut HandBack<S>) {
        match command {
            ToEngine::Feed { slot, feed } => {
                match self.feed_slots.iter().position(|&s| s == slot) {
                    Some(at) => {
                        let old = std::mem::replace(&mut self.feeds[at], feed);
                        back.give(Returned::Feed(old));
                    }
                    // Within the capacity reserved: one feed per slot.
                    None if self.feeds.len() < self.feeds.capacity() => {
                        self.feeds.push(feed);
                        self.feed_slots.push(slot);
                    }
                    None => back.give(Returned::Feed(feed)),
                }
            }
            ToEngine::Unfeed(slot) => self.unfeed(slot, back),
            // The sends are the real-time loop's (see `run_engine`).
            ToEngine::Sends(sends) => back.give(Returned::Sends(sends)),
            ToEngine::Clock(Clock::Held) => {
                // Keep running on the last model; let go of its source.
                let old = std::mem::replace(&mut self.clock, Clock::Held);
                back.give(Returned::Clock(old));
            }
            ToEngine::Clock(clock) => {
                if self.held.is_some() || matches!(self.clock, Clock::Fixed(_)) {
                    // It ran on another clock: settle on this one.
                    self.line.unlock();
                }
                self.held = None;
                let old = std::mem::replace(&mut self.clock, clock);
                back.give(Returned::Clock(old));
                while let Some(feed) = self.feeds.pop() {
                    self.feed_slots.pop();
                    back.give(Returned::Feed(feed));
                }
            }
        }
    }

    fn unfeed<S>(&mut self, slot: usize, back: &mut HandBack<S>) {
        if let Some(at) = self.feed_slots.iter().position(|&s| s == slot) {
            self.feed_slots.swap_remove(at);
            let feed = self.feeds.swap_remove(at);
            back.give(Returned::Feed(feed));
        }
    }

    /// The model to follow now.
    fn model(&mut self) -> Option<ClockModel> {
        match &self.clock {
            Clock::None => None,
            Clock::Fixed(model) => Some(*model),
            Clock::Source(source) => {
                if let Some(Some(model)) = source.try_clock() {
                    self.held = Some(model);
                }
                self.held
            }
            Clock::Held => self.held,
        }
    }

    /// One pass at local time `now` (read just before): publishes the card's
    /// clock, writes its inputs (once locked) and reads its outputs.
    pub fn tick(&mut self, now: i64) -> Result<(), Stale> {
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
                    self.write_inputs(now)?;
                    2
                }
            },
        };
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
        let to = present + DEFAULT_INPUT_LEAD;
        let mut from = self.next_in.unwrap_or(to);
        if from <= present || to.saturating_sub(from) > SKIP_GAP {
            // Fell behind the card (a stall, or settling): what is past
            // cannot be delivered; begin again a lead ahead.
            from = from.max(to);
        } else {
            // How far ahead of the card the input still was when this pass
            // came: the margin the last pass left.
            self.shared
                .lead_min
                .fetch_min(from as i64 - present as i64, Ordering::Relaxed);
        }
        let inputs = self.card.channels().0.min(MAX_CHANNELS);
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
            );
            if too_wide > 0 {
                self.shared
                    .too_wide
                    .fetch_add(too_wide as u64, Ordering::Relaxed);
            }
            for (feed, &slot) in self.feeds.iter().zip(&self.feed_slots) {
                let end = feed.first_channel + feed.channels;
                if end > inputs {
                    continue;
                }
                let peak = block
                    .chunks_exact(inputs)
                    .flat_map(|row| &row[feed.first_channel..end])
                    .fold(0f32, |p, s| p.max(s.abs()));
                raise_peak(&self.shared.receive_peaks[slot], peak);
            }
            self.card.write_input(from, block)?;
            from += n as u64;
        }
        self.next_in = Some(from);
        Ok(())
    }

    fn read_outputs(&mut self, now: i64) -> Result<(), Stale> {
        let Some(present) = self.present(now) else {
            return Ok(());
        };
        let to = present.saturating_sub(DEFAULT_OUTPUT_LAG);
        let mut from = self.next_out.unwrap_or(to);
        if from > to || to - from > SKIP_GAP {
            from = to;
        }
        let outputs = self.card.channels().1.min(MAX_CHANNELS);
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

    /// After the card was attached again: settle again, and write and read
    /// from the card's present.
    pub fn reattached(&mut self) {
        self.line.unlock();
        self.next_in = None;
        self.next_out = None;
    }

    /// The source of one send's packets: channels from `first_channel` of the
    /// card's output history.
    pub fn cut<'a>(
        &'a self,
        first_channel: usize,
        channels: usize,
        counters: &'a SendCounters,
    ) -> Cut<'a> {
        Cut {
            line: &self.line,
            history: &self.history,
            first_channel,
            channels,
            counters,
        }
    }
}

/// Cuts a send's packets from the card's output history.
pub struct Cut<'a> {
    line: &'a Line,
    history: &'a OutputHistory,
    first_channel: usize,
    channels: usize,
    counters: &'a SendCounters,
}

impl PacketSource for Cut<'_> {
    /// The packet for media frame `frame` carries the card's output from
    /// [`SEND_BEHIND`] frames before it, stamped with the frame it was taken
    /// at; silence while the card is settling.
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        let taken_at = frame - SEND_BEHIND;
        match self.line.card_frame(taken_at) {
            Some(card_frame) if self.channels > 0 => {
                let frames = samples.len() / self.channels;
                let real = self.history.take(
                    card_frame,
                    frames,
                    self.first_channel,
                    self.channels,
                    samples,
                );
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

/// One send on the real-time thread.
pub struct SendSlot {
    session: SendSession,
    first_channel: usize,
    channels: usize,
}

/// Puts the calling thread back on the ordinary policy, for work that may
/// block or allocate. Mach's standard policy takes no settings.
fn leave_real_time() {
    const THREAD_STANDARD_POLICY: u32 = 1;
    extern "C" {
        fn mach_thread_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        static mach_task_self_: u32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *mut u32, count: u32) -> i32;
    }
    let mut none = 0u32;
    // SAFETY: sets the policy of the calling thread and frees the port
    // name mach_thread_self gave.
    unsafe {
        let thread = mach_thread_self();
        thread_policy_set(thread, THREAD_STANDARD_POLICY, &mut none, 0);
        mach_port_deallocate(mach_task_self_, thread);
    }
}

fn enter_real_time(shared: &Shared) {
    if !paradiso::realtime::promote_current_thread(1_000_000, 300_000) {
        shared.realtime_refused.store(true, Ordering::Relaxed);
    }
}

/// The real-time thread: runs the engine each millisecond until told to
/// stop or the card is lost. Sends are dropped here, after it leaves
/// real-time scheduling, so their announcements are withdrawn; the engine,
/// holding the card and the feeds, is handed back to be dropped by the
/// caller.
pub fn run_engine(
    mut engine: Engine<RtCard>,
    mut sends: Vec<SendSlot>,
    commands: Receiver<ToEngine>,
    mut back: HandBack,
    needs: (u32, u32),
) -> Engine<RtCard> {
    let shared = engine.shared.clone();
    let (numer, denom) = timebase();
    let ticks_per_second = 1e9 * denom as f64 / numer as f64;
    enter_real_time(&shared);
    let mut next_tick = local_now_ns() + TICK_NS;
    while !shared.stop.load(Ordering::Relaxed) {
        take_commands(&mut engine, &mut sends, &commands, &mut back);
        if sends.is_empty() {
            net::sleep_until(next_tick);
            next_tick += TICK_NS;
            let now = local_now_ns();
            if now - next_tick > 10 * TICK_NS {
                next_tick = now + TICK_NS;
            }
        } else {
            // The first send waits for its packet's time; the rest are due
            // at the same moment.
            for (send, counters) in sends.iter_mut().zip(&shared.sends) {
                let mut cut = engine.cut(send.first_channel, send.channels, counters);
                send.session.send_next(&mut cut);
                counters.sent.store(send.session.sent(), Ordering::Relaxed);
            }
        }
        if engine.tick(local_now_ns()).is_err() {
            if let Some(stopped) = reattach(&mut engine, needs, &shared) {
                shared.note_stopped(stopped);
                break;
            }
        }
        shared
            .input_missing
            .store(engine.card.card.input_missing(), Ordering::Relaxed);
        // SAFETY: reads the host clock.
        let now_ticks = unsafe { mach_absolute_time() };
        let idle = card_idle(engine.card.time().host_ticks, now_ticks, ticks_per_second);
        shared.card_idle.store(idle, Ordering::Relaxed);
    }
    leave_real_time();
    drop(sends);
    drop(back);
    engine
}

/// Carries out the main thread's commands, as long as everything handed
/// back has gone (see [`HandBack`]); new sends replace `sends`, and count
/// their packets from 0.
fn take_commands<C: CardIo, S>(
    engine: &mut Engine<C>,
    sends: &mut Vec<S>,
    commands: &Receiver<ToEngine<S>>,
    back: &mut HandBack<S>,
) {
    while back.ready() {
        let Ok(command) = commands.try_recv() else {
            return;
        };
        match command {
            ToEngine::Sends(new) => {
                let old = std::mem::replace(sends, new);
                for counters in &engine.shared.sends {
                    counters.sent.store(0, Ordering::Relaxed);
                }
                back.give(Returned::Sends(old));
            }
            command => engine.command(command, back),
        }
    }
}

/// The card changed under the command: attach again, off real-time
/// scheduling. Gives why the command must stop, if it must.
fn reattach(engine: &mut Engine<RtCard>, needs: (u32, u32), shared: &Shared) -> Option<Stopped> {
    leave_real_time();
    shared.waiting_for_card.store(true, Ordering::Relaxed);
    let stopped = loop {
        let reattached = match engine.card.card.reattach() {
            Ok(()) => {
                engine.card.reread();
                let (inputs, outputs) = Card::channels(&engine.card.card);
                Reattached::Counts(inputs, outputs)
            }
            Err(AttachError::Busy { pid }) => Reattached::Busy(pid),
            Err(_) => Reattached::Unavailable,
        };
        match after_reattach(reattached, needs) {
            AfterStale::CarryOn => {
                engine.reattached();
                break None;
            }
            AfterStale::Stop(stopped) => break Some(stopped),
            AfterStale::TryAgain if shared.stop.load(Ordering::Relaxed) => break None,
            AfterStale::TryAgain => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    shared.waiting_for_card.store(false, Ordering::Relaxed);
    if stopped.is_none() {
        enter_real_time(shared);
    }
    stopped
}

// ------------------------------------------------------------ the main side

/// The command's network, as the main thread uses it: the PTP service if
/// there is one, the browser if there are receives, and the mapping's sends.
pub struct Live {
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    browser: Option<Browser>,
    mapping: Mapping,
}

impl Network for Live {
    type Session = ReceiveSession;
    type Send = SendSlot;

    fn has_ptp(&self) -> bool {
        self.ptp.is_some()
    }

    fn ptp_model(&self) -> Option<ClockModel> {
        self.ptp.as_ref().and_then(|ptp| ptp.clock())
    }

    fn ptp_jitter_ns(&self) -> f64 {
        self.ptp
            .as_ref()
            .map_or(0.0, |ptp| ptp.status().follower.jitter_ns)
    }

    fn ptp_grandmaster(&self) -> String {
        self.ptp
            .as_ref()
            .map(|ptp| ptp.status().grandmaster().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
        self.ptp.clone().map(|ptp| ptp as Arc<dyn ClockSource>)
    }

    fn find(&self, name: &str) -> Option<StreamInfo> {
        self.browser.as_ref().and_then(|browser| browser.find(name))
    }

    fn start(
        &mut self,
        stream: &StreamInfo,
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<ReceiveSession, String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        ReceiveSession::start(self.interface, stream, ptp, options).map_err(|e| e.to_string())
    }

    fn open_sends(&mut self, model: ClockModel) -> Result<Vec<SendSlot>, String> {
        open_sends(
            self.interface,
            &self.mapping,
            self.domain,
            self.ptp.clone(),
            model,
        )
        .map_err(|e| e.to_string())
    }
}

impl Session for ReceiveSession {
    fn timing_is_ptp(&self) -> bool {
        matches!(ReceiveSession::timing(self), Timing::Ptp)
    }

    fn stats(&self) -> ReceiverStats {
        ReceiveSession::stats(self)
    }

    fn last_packet_ns(&self) -> Option<i64> {
        ReceiveSession::last_packet_ns(self)
    }

    fn stopped(&self) -> bool {
        ReceiveSession::health(self) == Health::Stopped
    }

    fn settled(&self) -> bool {
        ReceiveSession::settled(self)
    }

    fn clock(&self) -> Arc<dyn ClockSource> {
        ReceiveSession::clock(self)
    }

    /// Its width is the stream's, which equals the range's (checked before
    /// it started).
    fn feed(&self, range: Range) -> InputFeed {
        InputFeed {
            first_channel: (range.first - 1) as usize,
            channels: range.size() as usize,
            reader: self.reader(),
            media: self.media(),
            delay_frames: self.read_behind_frames().max(LEAST_DELAY),
        }
    }
}

impl Superseded for SendSlot {
    fn leave_announced(&mut self) {
        self.session.leave_announced();
    }
}

/// Starts the PTP service; under --free-run, a service that cannot start
/// (its ports taken, say) is done without, with a note to print, since free
/// running is the way out then.
fn ptp_unless_free_run<T, E: Display>(
    started: Result<T, E>,
    free_run: bool,
) -> Result<(Option<T>, Option<String>), E> {
    match started {
        Ok(ptp) => Ok((Some(ptp), None)),
        Err(error) if free_run => Ok((
            None,
            Some(format!(
                "PTP could not start ({error}); free-running without it: the card and the \
                 sends stay on this Mac's clock."
            )),
        )),
        Err(error) => Err(error),
    }
}

/// Packets sent in the last second, from a send's count now and a second
/// ago. A send reopened under PTP counts from 0 again (the real-time thread
/// sets its count to 0 as it takes the new sends): its count then is all
/// it sent since.
fn packets_since(sent: u64, before: u64) -> u64 {
    if sent >= before {
        sent - before
    } else {
        sent
    }
}

/// What to say when `--link-offset-ms` asks for less than the card's least
/// delay ([`LEAST_DELAY`], 5 ms), which receives are then read at.
fn link_offset_raised(ms: f64) -> Option<String> {
    let frames = (ms * 48.0).round() as u32;
    (frames < LEAST_DELAY).then(|| {
        format!(
            "--link-offset-ms {ms} is below the card's least delay: receives are read {} ms \
             ({LEAST_DELAY} frames) behind their timestamps.",
            LEAST_DELAY as f64 / 48.0
        )
    })
}

/// The highest (input, output) channel the mapping names.
fn needs(mapping: &Mapping) -> (u32, u32) {
    let inputs = mapping.receives.iter().map(|r| r.channels.last).max();
    let outputs = mapping.sends.iter().map(|s| s.channels.last).max();
    (inputs.unwrap_or(0), outputs.unwrap_or(0))
}

/// Sizes the card as the mapping asks, waiting for the change to land.
fn size_card(card: &mut Card, mapping: &Mapping) -> crate::Result<()> {
    let (inputs, outputs) = Card::channels(card);
    let want = mapping.card_size((inputs as u32, outputs as u32));
    if want == (inputs as u32, outputs as u32) {
        return Ok(());
    }
    control::set_channels(want.0, want.1)?;
    eprintln!(
        "Sizing the card to {} in, {} out (from {inputs} in, {outputs} out)...",
        want.0, want.1
    );
    let give_up = local_now_ns() + RESIZE_NS;
    while local_now_ns() < give_up {
        // The heartbeat (it does nothing until the card is ours again).
        card.publish_clock(1.0);
        std::thread::sleep(Duration::from_millis(100));
        match card.reattach() {
            Ok(()) if Card::channels(card) == (want.0 as usize, want.1 as usize) => return Ok(()),
            Ok(()) => {}
            Err(error @ AttachError::Busy { .. }) => return Err(error.into()),
            Err(_) => {}
        }
    }
    Err(format!(
        "the card did not take {} in, {} out within 5 s",
        want.0, want.1
    )
    .into())
}

/// Reads and checks the mapping from the file and the flags.
fn read_mapping(args: &CardArgs) -> crate::Result<Mapping> {
    let mut mapping = match &args.file {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            mapping::from_toml(&text)?
        }
        None => Mapping::default(),
    };
    mapping.merge_flags(&args.receives, &args.sends, args.inputs, args.outputs)?;
    mapping.check()?;
    if let Some(ms) = args.link_offset_ms {
        if !(ms.is_finite() && (0.0..=1000.0).contains(&ms)) {
            return Err("--link-offset-ms takes 0 to 1000".into());
        }
        if let Some(note) = link_offset_raised(ms) {
            eprintln!("{note}");
        }
    }
    Ok(mapping)
}

pub fn run(
    interface: Ipv4Addr,
    options: PtpOptions,
    lookup: Lookup,
    args: CardArgs,
) -> crate::Result<()> {
    let mapping = read_mapping(&args)?;
    if !control::installed() {
        return Err(AttachError::NotInstalled.into());
    }
    let mut card = Card::own()?;
    // From here until the real-time thread runs, the heartbeat is kept up
    // by hand: another program may take a card whose owner is silent for 2 s.
    size_card(&mut card, &mapping)?;
    card.publish_clock(1.0);
    let (inputs, outputs) = Card::channels(&card);
    eprintln!("Owning the Paradiso sound card: {inputs} in, {outputs} out.");
    if let Err(error) = control::clear_names()
        .and_then(|()| control::set_names(&mapping.input_names(), &mapping.output_names()))
    {
        eprintln!("Channel names not set: {error}");
    }
    card.publish_clock(1.0);

    // The clock. With --stream-clock PTP is started only for sends that
    // need it; with --free-run it is started but not waited for, and takes
    // the clock if it locks later.
    let use_ptp = !args.stream_clock || (!mapping.sends.is_empty() && !args.free_run);
    let ptp = match use_ptp {
        true => {
            let (ptp, note) =
                ptp_unless_free_run(PtpService::start(interface, options), args.free_run)?;
            if let Some(note) = note {
                eprintln!("{note}");
            }
            ptp.map(Arc::new)
        }
        false => None,
    };
    let locked = match &ptp {
        Some(ptp) if !args.free_run => wait_for_lock(&card, ptp, 15),
        _ => None,
    };
    if crate::stopped() {
        return Ok(());
    }
    let (clock, engine_clock, send_model) = match (locked, &ptp) {
        (Some(model), Some(ptp)) => (CardClock::Ptp, Clock::Source(ptp.clone()), Some(model)),
        _ if mapping.sends.is_empty() => (CardClock::Waiting, Clock::None, None),
        _ if args.free_run => {
            let model = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
            (CardClock::Mac, Clock::Fixed(model), Some(model))
        }
        _ => {
            return Err("no PTP master on this network; AES67 receivers need one. \
                        Add --grandmaster to serve the clock from this machine, or \
                        --free-run to send without one"
                .into())
        }
    };
    let later = match ptp.is_some() {
        true => " until PTP locks",
        false => "",
    };
    match clock {
        CardClock::Waiting => {
            eprintln!("No PTP lock: the card follows the first stream's own clock{later}.")
        }
        CardClock::Mac => {
            eprintln!("Free-running: the card and the sends on this Mac's clock{later}.")
        }
        _ => {}
    }

    let sends = match send_model {
        Some(model) => open_sends(
            interface,
            &mapping,
            options.domain,
            ptp.clone().filter(|_| clock == CardClock::Ptp),
            model,
        )?,
        None => Vec::new(),
    };
    if clock == CardClock::Ptp && !sends.is_empty() {
        if let Some(note) = ptp
            .as_ref()
            .and_then(|ptp| noisy_sends_note(ptp.status().follower.jitter_ns))
        {
            eprintln!("{note}");
        }
    }
    card.publish_clock(1.0);
    let browser = match mapping.receives.is_empty() {
        true => None,
        false => Some(crate::start_browser(interface, &lookup)?),
    };
    card.publish_clock(1.0);

    // The real-time thread.
    timebase();
    let receives = mapping.receives.len();
    let shared = Arc::new(Shared::new(receives, sends.len()));
    let engine = Engine::new(RtCard::new(card), engine_clock, receives, shared.clone());
    let (commands_room, back_room) = queue_sizes(receives);
    let (to_engine, commands) = sync_channel(commands_room);
    let (back, returned) = sync_channel(back_room);
    let back = HandBack::new(back, receives);
    let needs = needs(&mapping);
    let thread = std::thread::Builder::new()
        .name("paradiso-card".into())
        .spawn(move || run_engine(engine, sends, commands, back, needs))?;

    let mut main = Main::new(
        Live {
            interface,
            domain: options.domain,
            ptp,
            browser,
            mapping: mapping.clone(),
        },
        options.domain,
        ReceiveOptions {
            stream_clock: args.stream_clock,
            hold_delay: args.hold_delay,
            read_behind_frames: args.link_offset_ms.map(|ms| (ms * 48.0).round() as u32),
        },
        clock,
        mapping
            .receives
            .iter()
            .map(|r| Receive::new(r.stream.clone(), r.channels))
            .collect(),
        to_engine,
        !mapping.sends.is_empty(),
    );
    let result = main_loop(&mut main, &shared, &mapping, &returned, &args, &thread);

    // Stop the real-time thread (it drops the sends, withdrawing their
    // announcements), then leave the streams, then release the card.
    shared.stop.store(true, Ordering::Relaxed);
    let joined = thread.join();
    // A send that has sent a packet has announced itself (its first
    // send_next announces); its count is set to 0 when it takes over.
    main.let_go_superseded(|index| {
        shared
            .sends
            .get(index)
            .is_some_and(|counters| counters.sent.load(Ordering::Relaxed) > 0)
    });
    main.receives.clear();
    while returned.try_recv().is_ok() {}
    match joined {
        Ok(engine) => {
            drop(engine);
            eprintln!("Stopped: sends withdrawn, streams left, card released.");
            result
        }
        Err(_) => Err("the card's thread failed; the card is released".into()),
    }
}

/// Waits up to `seconds` for a PTP lock, as `paradiso send` does, keeping
/// the card's heartbeat up meanwhile.
fn wait_for_lock(card: &Card, ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    let mut said = false;
    while !crate::stopped() && local_now_ns() < give_up {
        card.publish_clock(1.0);
        if let Some(model) = ptp.clock() {
            eprintln!("{}", crate::ptp_line(&ptp.status()));
            return Some(model);
        }
        if !said {
            eprintln!("PTP: waiting up to {seconds} s for a lock...");
            said = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Opens the mapping's sends on `model`, under `ptp` if given.
fn open_sends(
    interface: Ipv4Addr,
    mapping: &Mapping,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    model: ClockModel,
) -> crate::Result<Vec<SendSlot>> {
    let mut sends = Vec::with_capacity(mapping.sends.len());
    for map in &mapping.sends {
        let session = SendSession::open(
            interface,
            SendConfig {
                name: map.name.clone(),
                destination: map.destination,
                port: map.port.unwrap_or(5004),
                channels: map.channels.size() as u16,
                domain,
            },
            ptp.clone(),
            model,
        )?;
        eprintln!("Sending {} from outputs {}", session.stream(), map.channels);
        sends.push(SendSlot {
            session,
            first_channel: (map.channels.first - 1) as usize,
            channels: map.channels.size() as usize,
        });
    }
    Ok(sends)
}

fn main_loop(
    main: &mut Main<Live>,
    shared: &Shared,
    mapping: &Mapping,
    returned: &Receiver<Returned>,
    args: &CardArgs,
    thread: &std::thread::JoinHandle<Engine<RtCard>>,
) -> crate::Result<()> {
    let until = crate::deadline(args.seconds);
    let mut settle = SettleTimer::default();
    let needs = needs(mapping);
    let mut events = Vec::new();
    let mut next_report = local_now_ns() + 1_000_000_000;
    let mut last_sent = vec![0u64; mapping.sends.len()];
    let mut told_refused = false;
    while !crate::stopped() && local_now_ns() < until {
        if let Some(stopped) = shared.stopped(needs) {
            return Err(stopped_words(&stopped).into());
        }
        if thread.is_finished() {
            // It ends on its own only for a reason it gives, or by failing.
            return Err(match shared.stopped(needs) {
                Some(stopped) => stopped_words(&stopped).into(),
                None => "the card's thread ended unexpectedly".into(),
            });
        }
        // What the real-time thread let go of is dropped here (sends
        // dropped are withdrawn), a late PTP lock is judged, and the sends
        // are opened again when due.
        main.housekeeping(returned, local_now_ns());
        match &mut main.net.browser {
            Some(browser) => {
                browser.poll(&mut events)?;
                events.clear();
                let now = local_now_ns();
                for slot in 0..main.receives.len() {
                    main.look_after(slot, now);
                }
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
        if !told_refused && shared.realtime_refused.load(Ordering::Relaxed) {
            told_refused = true;
            eprintln!(
                "Real-time scheduling was refused; the card may miss frames when the Mac is busy."
            );
        }

        let now = local_now_ns();
        if now < next_report {
            continue;
        }
        next_report += 1_000_000_000;
        let line_state = shared.line_state.load(Ordering::Relaxed);
        let settled_for = settle.settling_for(line_state == 1, main.clock, now);
        let clock = match (line_state, main.clock) {
            (0, _) => ClockLine::Waiting,
            (1, CardClock::Waiting) => ClockLine::Held,
            (1, clock) if settled_for.is_some_and(|ns| ns > LONG_SETTLE_NS) => {
                ClockLine::SettlingLong {
                    clock,
                    seconds: (settled_for.unwrap_or(0) / 1_000_000_000) as u64,
                    why: settle_why(
                        shared.card_idle.load(Ordering::Relaxed),
                        clock,
                        main.net
                            .ptp
                            .as_ref()
                            .map(|ptp| ptp.status().follower.jitter_ns),
                    ),
                }
            }
            (1, clock) => ClockLine::Settling(clock),
            (_, CardClock::Ptp) => match &main.net.ptp {
                Some(ptp) => ClockLine::Ptp(crate::ptp_line(&ptp.status())),
                None => ClockLine::Settling(CardClock::Ptp),
            },
            (_, CardClock::Stream) => ClockLine::StreamTimed(
                main.clock_owner
                    .map(|slot| main.receives[slot].name.clone())
                    .unwrap_or_default(),
            ),
            (_, CardClock::Mac) => ClockLine::FreeRunning,
            (_, CardClock::Waiting) => ClockLine::Held,
        };
        let lead = shared.lead_min.swap(i64::MAX, Ordering::Relaxed);
        let card = CardLine {
            clock,
            resyncs: shared.resyncs.load(Ordering::Relaxed),
            input_missing: shared.input_missing.load(Ordering::Relaxed),
            lead_frames: (lead != i64::MAX).then_some(lead),
            feeds_too_wide: shared.too_wide.load(Ordering::Relaxed),
            waiting_for_card: shared.waiting_for_card.load(Ordering::Relaxed),
        };
        let mut streams = Vec::new();
        for (slot, receive) in main.receives.iter_mut().enumerate() {
            let peak = take_peak(&shared.receive_peaks[slot]);
            let state = match &receive.running {
                Some(running) if running.fed => {
                    let stats = running.session.stats();
                    let state = StreamState::Receiving {
                        packets: stats.packets - receive.last.packets,
                        lost: stats.lost,
                        late: stats.too_late,
                        peak,
                    };
                    receive.last = stats;
                    state
                }
                _ => StreamState::Silent(receive.silence.clone()),
            };
            streams.push(StreamLine {
                name: receive.name.clone(),
                range: receive.range,
                state,
            });
        }
        for (index, map) in mapping.sends.iter().enumerate() {
            let counters = &shared.sends[index];
            let sent = counters.sent.load(Ordering::Relaxed);
            streams.push(StreamLine {
                name: map.name.clone(),
                range: map.channels,
                state: StreamState::Sending {
                    packets: packets_since(sent, last_sent[index]),
                    peak: take_peak(&counters.peak),
                    silent: counters.silent.load(Ordering::Relaxed),
                },
            });
            last_sent[index] = sent;
        }
        println!("{}", status_line(&card, &streams));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_link_offset_below_the_least_delay_is_said_to_be_raised() {
        let note = super::link_offset_raised(1.0).expect("1 ms is raised");
        assert!(note.contains("5 ms (240 frames)"), "{note}");
        assert!(super::link_offset_raised(0.0).is_some());
        assert!(super::link_offset_raised(4.9).is_some());
        assert_eq!(super::link_offset_raised(5.0), None);
        assert_eq!(super::link_offset_raised(10.0), None);
    }
    use super::*;
    use paradiso::ring::{ring, RingWriter};
    use paradiso::send_session::FRAMES_PER_PACKET;
    use std::cell::RefCell;

    const PTP_NOW: i64 = 1_797_000_000_000_000_000;
    const START: i64 = 6_000_000_000;
    const MS: i64 = 1_000_000;
    const MEDIA: MediaClock = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };

    #[test]
    fn whole_24_bit_steps_survive_l24_bit_for_bit() {
        // The bench's --steps24 signal (k / 2^23, 1 <= |k| <= 838) through
        // a send's encoding and a receive's decoding.
        use paradiso::proto::pcm::{decode_f32, encode_f32, Encoding};
        let samples: Vec<f32> = (-838i32..=838)
            .filter(|k| *k != 0)
            .map(|k| k as f32 / 8_388_608.0)
            .collect();
        let mut bytes = vec![0u8; samples.len() * 3];
        assert_eq!(encode_f32(Encoding::L24, &samples, &mut bytes), bytes.len());
        let mut back = vec![1.0f32; samples.len()];
        assert_eq!(decode_f32(Encoding::L24, &bytes, &mut back), samples.len());
        for (a, b) in samples.iter().zip(&back) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        assert!(samples.iter().all(|s| s.abs() <= 1e-4));
    }

    #[test]
    fn local_time_becomes_host_ticks_exactly() {
        // Apple silicon: 125/3 ns a tick.
        assert_eq!(ns_to_ticks(0, (125, 3)), 0);
        assert_eq!(ns_to_ticks(1_000_000_000, (125, 3)), 24_000_000);
        assert_eq!(ns_to_ticks(125, (125, 3)), 3);
        assert_eq!(ns_to_ticks(41, (125, 3)), 1);
        // Intel: a tick is a nanosecond.
        assert_eq!(ns_to_ticks(123_456_789, (1, 1)), 123_456_789);
        // Large times keep their precision.
        let day = 86_400 * 1_000_000_000i64;
        assert_eq!(ns_to_ticks(day * 365, (125, 3)), 24_000_000 * 86_400 * 365);
        assert_eq!(ns_to_ticks(-5, (125, 3)), 0);
    }

    #[test]
    fn the_local_clock_is_the_host_clock() {
        // Read in close order, the two agree within the reads' spacing.
        for _ in 0..10 {
            // SAFETY: reads the host clock.
            let before = unsafe { mach_absolute_time() };
            let ticks = ns_to_ticks(local_now_ns(), timebase());
            let after = unsafe { mach_absolute_time() };
            let slack = 2 * 24_000; // 2 ms, at most, in ticks of 1/24 MHz
            assert!(
                ticks + slack >= before && ticks <= after + slack,
                "{before} {ticks} {after}"
            );
        }
    }

    /// A card that follows the published line at once and exactly; before
    /// one it runs at 48 kHz on the local clock.
    struct FakeCard {
        state: RefCell<Fake>,
    }

    struct Fake {
        line: Option<(i64, f64, f64)>,
        channels: (usize, usize),
        /// Every input write: (first frame, samples).
        writes: Vec<(u64, Vec<f32>)>,
    }

    impl FakeCard {
        fn new(inputs: usize, outputs: usize) -> FakeCard {
            FakeCard {
                state: RefCell::new(Fake {
                    line: None,
                    channels: (inputs, outputs),
                    writes: Vec::new(),
                }),
            }
        }

        fn take_writes(&self) -> Vec<(u64, Vec<f32>)> {
            std::mem::take(&mut self.state.borrow_mut().writes)
        }
    }

    impl CardIo for FakeCard {
        fn channels(&self) -> (usize, usize) {
            self.state.borrow().channels
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            match self.state.borrow().line {
                Some((at, frame, ratio)) => frame + (local_ns - at) as f64 * 48e-6 * ratio,
                None => 2_000_000.0 + (local_ns - START) as f64 * 48e-6,
            }
        }
        fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
            self.state.borrow_mut().line = Some((local_ns, frame, ratio));
        }
        fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
            self.state
                .borrow_mut()
                .writes
                .push((frame, samples.to_vec()));
            Ok(())
        }
        fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
            let outputs = self.state.borrow().channels.1;
            for (i, row) in out.chunks_exact_mut(outputs).enumerate() {
                for (c, sample) in row.iter_mut().enumerate() {
                    *sample = output(frame + i as u64, c);
                }
            }
            Ok(out.len() / outputs)
        }
    }

    /// What the fake card's output holds at a frame and channel.
    fn output(frame: u64, channel: usize) -> f32 {
        (frame % 1_000_000) as f32 + 1.0 + channel as f32 * 0.25
    }

    /// A received sample, by RTP timestamp and channel; never zero.
    fn value(ts: u32, channel: usize) -> f32 {
        let v = (ts % 100_000) as f32 + 1.0;
        if channel == 0 {
            v
        } else {
            -v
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
        next: Option<u32>,
    }

    impl Sender {
        fn new(writer: RingWriter, media: MediaClock) -> Sender {
            Sender {
                writer,
                media,
                next: None,
            }
        }

        /// Puts every frame up to the present.
        fn run_to(&mut self, model: &ClockModel, now: i64) {
            let head = self.media.timestamp_at(model.ptp_ns(now));
            let from = *self.next.get_or_insert(head.wrapping_sub(4_800));
            let frames = head.wrapping_sub(from);
            let samples: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    let ts = from.wrapping_add(i);
                    [value(ts, 0), value(ts, 1)]
                })
                .collect();
            self.writer.put(from, &samples);
            self.next = Some(head);
        }
    }

    struct Bench {
        engine: Engine<FakeCard>,
        shared: Arc<Shared>,
        back: HandBack,
        returned: Receiver<Returned>,
        now: i64,
    }

    impl Bench {
        fn new(clock: Clock, receives: usize, sends: usize) -> Bench {
            let shared = Arc::new(Shared::new(receives, sends));
            let engine = Engine::new(FakeCard::new(6, 4), clock, receives, shared.clone());
            let (back, returned) = sync_channel(16);
            let back = HandBack::new(back, receives);
            Bench {
                engine,
                shared,
                back,
                returned,
                now: START,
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

        fn command(&mut self, command: ToEngine) {
            self.engine.command(command, &mut self.back);
        }
    }

    fn feed(
        first_channel: usize,
        reader: paradiso::ring::RingReader,
        media: MediaClock,
    ) -> InputFeed {
        InputFeed {
            first_channel,
            channels: 2,
            reader,
            media,
            delay_frames: 480,
        }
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
        assert!(
            (0..=DEFAULT_INPUT_LEAD as i64).contains(&lead),
            "lead {lead}"
        );

        bench.command(ToEngine::Unfeed(0));
        assert!(matches!(bench.returned.try_recv(), Ok(Returned::Feed(_))));
        bench.run(100, Some((&mut sender, &model)));
        let writes = bench.engine.card.take_writes();
        assert!(!writes.is_empty());
        assert_forward(&writes, 6, Some(end));
        assert!(writes.iter().all(|(_, s)| s.iter().all(|&v| v == 0.0)));
    }

    #[test]
    fn a_send_cuts_its_channels_from_the_history_and_is_silent_while_settling() {
        let model = model(-30e-6);
        let mut bench = Bench::new(Clock::Fixed(model), 0, 1);
        let mut samples = vec![9.0f32; FRAMES_PER_PACKET as usize * 2];
        let frame = MEDIA.frame(model.ptp_ns(START)) - 48;
        {
            let mut cut = bench.engine.cut(1, 2, &bench.shared.sends[0]);
            let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
            assert_eq!(taken, frame - SEND_BEHIND);
        }
        assert!(samples.iter().all(|&s| s == 0.0));
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 1);

        bench.settle(None);
        bench.run(20, None);
        // The packet whose last frame is now.
        let frame = MEDIA.frame(model.ptp_ns(bench.now)) - 48;
        let mut cut = bench.engine.cut(1, 2, &bench.shared.sends[0]);
        let taken = cut.fill(frame, &model, &MEDIA, &mut samples);
        assert_eq!(taken, frame - SEND_BEHIND);
        let card_frame = bench.engine.line.card_frame(taken).unwrap() as u64;
        for (i, row) in samples.as_chunks::<2>().0.iter().enumerate() {
            let f = card_frame + i as u64;
            assert_eq!(*row, [output(f, 1), output(f, 2)], "card frame {f}");
        }
        assert_eq!(bench.shared.sends[0].silent.load(Ordering::Relaxed), 1);
        assert!(take_peak(&bench.shared.sends[0].peak) > 0.0);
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
                Returned::Sends(_) => unreachable!(),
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
    fn no_command_is_dropped_or_reordered_when_the_queue_is_full() {
        let (to, from) = sync_channel(2);
        let mut outbox: Outbox = Outbox::new();
        for slot in 0..5 {
            outbox.push(ToEngine::Unfeed(slot));
        }
        outbox.flush(&to);
        let mut got = Vec::new();
        while let Ok(ToEngine::Unfeed(slot)) = from.try_recv() {
            got.push(slot);
        }
        assert_eq!(got, [0, 1]);
        assert_eq!(outbox.pending.len(), 3);
        // Later passes send the rest, in order, as room is made.
        outbox.flush(&to);
        while let Ok(ToEngine::Unfeed(slot)) = from.try_recv() {
            got.push(slot);
        }
        outbox.flush(&to);
        while let Ok(ToEngine::Unfeed(slot)) = from.try_recv() {
            got.push(slot);
        }
        assert_eq!(got, [0, 1, 2, 3, 4]);
        assert_eq!(outbox.pending.len(), 0);
    }

    #[test]
    fn the_queues_hold_everything_one_pass_can_send_and_hand_back() {
        for receives in [0, 1, 16, 256] {
            let (commands, back) = queue_sizes(receives);
            // A takeover: a clock, the sends, and a feed for every receive.
            assert!(commands >= receives + 2);
            // Between two drains: two queues' worth of commands each handing
            // one item back, every feed that was on the card, the old clock.
            assert!(back > 2 * commands + receives);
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
        let mut cut = bench.engine.cut(0, 2, &bench.shared.sends[0]);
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
            Ok(Returned::Feed(old)) => assert_eq!(old.first_channel, 0),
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
        let shared = Arc::new(Shared::new(3, 0));
        let mut engine = Engine::new(FakeCard::new(6, 4), Clock::None, 3, shared);
        // A main thread that stalled: the queue back has room for one.
        let (back, returned) = sync_channel(1);
        let mut back: HandBack<()> = HandBack::new(back, 3);
        let room = back.kept.capacity();
        assert!(room > 3, "room for the old clock and every feed");
        let (to, commands) = sync_channel(16);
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
        let mut sends: Vec<()> = Vec::new();
        take_commands(&mut engine, &mut sends, &commands, &mut back);
        assert_eq!(engine.feeds.len(), 0);
        assert_eq!(back.kept.len(), 3);
        // Kept without allocating, and the next command waits.
        assert_eq!(back.kept.capacity(), room);
        take_commands(&mut engine, &mut sends, &commands, &mut back);
        assert_eq!(back.kept.len(), 3);
        let mut got = Vec::new();
        for _ in 0..10 {
            if let Ok(item) = returned.try_recv() {
                got.push(matches!(item, Returned::Clock(_)));
            }
            take_commands(&mut engine, &mut sends, &commands, &mut back);
        }
        // Nothing dropped, in order: the clock, then the three feeds.
        assert_eq!(got, [true, false, false, false]);
        assert!(back.kept.is_empty());
        // Then the Unfeed was taken (with no feed on the card, nothing back).
        assert!(commands.try_recv().is_err());
        assert!(returned.try_recv().is_err());
    }

    #[test]
    fn new_sends_count_from_zero() {
        let shared = Arc::new(Shared::new(0, 1));
        shared.sends[0].sent.store(5_000, Ordering::Relaxed);
        let mut engine = Engine::new(FakeCard::new(6, 4), Clock::None, 0, shared.clone());
        let (back, returned) = sync_channel(4);
        let mut back: HandBack<u8> = HandBack::new(back, 0);
        let (to, commands) = sync_channel(4);
        let mut sends = vec![1u8];
        to.try_send(ToEngine::Sends(vec![2u8])).ok().unwrap();
        take_commands(&mut engine, &mut sends, &commands, &mut back);
        assert_eq!(sends, [2]);
        assert_eq!(shared.sends[0].sent.load(Ordering::Relaxed), 0);
        assert!(matches!(returned.try_recv(), Ok(Returned::Sends(old)) if old == [1]));
        // The status line's count for the second after.
        assert_eq!(packets_since(1_000, 5_000), 1_000);
        assert_eq!(packets_since(6_000, 5_000), 1_000);
        assert_eq!(packets_since(0, 5_000), 0);
    }

    #[test]
    fn under_free_run_ptp_that_cannot_start_is_done_without() {
        let refused: Result<u8, &str> = Err("address in use");
        let (ptp, note) = ptp_unless_free_run(refused, true).unwrap();
        assert_eq!(ptp, None);
        assert!(note.unwrap().contains("address in use"));
        assert_eq!(ptp_unless_free_run(refused, false), Err("address in use"));
        assert_eq!(
            ptp_unless_free_run(Ok::<u8, &str>(7), true),
            Ok((Some(7), None))
        );
        assert_eq!(
            ptp_unless_free_run(Ok::<u8, &str>(7), false),
            Ok((Some(7), None))
        );
    }

    #[test]
    fn a_card_time_read_that_gave_up_is_the_last_good_one() {
        let good = CardTime {
            host_ticks: 24_000_000,
            frame: 48_000,
            ticks_per_frame: 500.0,
        };
        let last = Cell::new(CardTime {
            host_ticks: 0,
            frame: 0,
            ticks_per_frame: 0.0,
        });
        assert_eq!(latest_time(Some(good), &last), good);
        assert_eq!(latest_time(None, &last), good);
        let at = 2_000_000_000;
        let frame = frame_on(latest_time(None, &last), at);
        assert!(frame.is_finite());
        assert_eq!(frame, good.frame_at(ns_to_ticks(at, timebase())));
    }

    /// A card running on this Mac's clock at exactly 48 kHz, as a card with
    /// no owner does (it takes no published line), whose time reads give up
    /// on every third try.
    struct FlakyCard {
        card: FakeCard,
        tries: Cell<u64>,
        last: Cell<CardTime>,
        /// A give-up read as all zeros, as Card::time gives after its tries.
        as_zeros: bool,
    }

    impl FlakyCard {
        /// Its zero timestamp: frame 2,000,000 at START.
        fn card_time(&self) -> CardTime {
            let (numer, denom) = timebase();
            CardTime {
                host_ticks: ns_to_ticks(START, (numer, denom)),
                frame: 2_000_000,
                ticks_per_frame: 1e9 * denom as f64 / numer as f64 / 48_000.0,
            }
        }
    }

    impl CardIo for FlakyCard {
        fn channels(&self) -> (usize, usize) {
            self.card.channels()
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            let tries = self.tries.get() + 1;
            self.tries.set(tries);
            let read = (!tries.is_multiple_of(3)).then(|| self.card_time());
            let time = match (read, self.as_zeros) {
                (None, true) => CardTime {
                    host_ticks: 0,
                    frame: 0,
                    ticks_per_frame: 0.0,
                },
                (read, _) => latest_time(read, &self.last),
            };
            frame_on(time, local_ns)
        }
        fn publish_line(&self, _: i64, _: f64, _: f64) {}
        fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
            self.card.write_input(frame, samples)
        }
        fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
            self.card.read_output(frame, out)
        }
    }

    #[test]
    fn card_time_reads_that_give_up_neither_resync_nor_unlock_the_line() {
        let resyncs = |as_zeros: bool| {
            let shared = Arc::new(Shared::new(0, 0));
            let card = FlakyCard {
                card: FakeCard::new(6, 4),
                tries: Cell::new(0),
                last: Cell::new(CardTime {
                    host_ticks: 0,
                    frame: 0,
                    ticks_per_frame: 0.0,
                }),
                as_zeros,
            };
            card.last.set(card.card_time());
            let mut engine = Engine::new(card, Clock::Fixed(model(0.0)), 0, shared.clone());
            let mut now = START;
            let mut locked_at = None;
            for ms in 0..20_000 {
                now += MS;
                engine.tick(now).unwrap();
                if locked_at.is_none() && shared.line_state.load(Ordering::Relaxed) == 2 {
                    locked_at = Some(ms);
                }
            }
            (
                locked_at,
                shared.resyncs.load(Ordering::Relaxed),
                shared.line_state.load(Ordering::Relaxed),
            )
        };
        let (locked_at, resyncs_kept, state) = resyncs(false);
        assert!(locked_at.is_some());
        assert_eq!((resyncs_kept, state), (0, 2));
        // Read as zeros instead, the give-ups keep it from locking at all.
        let (locked_at, resyncs, _) = resyncs(true);
        assert!(
            locked_at.is_none() || resyncs > 0,
            "{locked_at:?} {resyncs}"
        );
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
}
