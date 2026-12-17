// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Linux bridge host's timing, pure: its cycle and margins at a rate
//! ([`CardTiming`]), which pass starts a cycle ([`Cycler`]), where each
//! cycle's audio goes in the card's frames ([`Cursor`]), and the cycle to
//! force in a graph at another rate ([`quantum_for`]), and who starts the
//! cycles, the bridge's real-time thread or the card's own fallback
//! ([`Handover`]). Built and tested everywhere; the host itself needs
//! PipeWire.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use crate::rules::CardFormat;

/// The host's cycle, in packets of a millisecond (as AES67 counts one at
/// the rate: 48 frames at 44.1 and 48 kHz): 5 ms, as `receive --card` and
/// `send --card` default to.
pub(crate) const CYCLE_PACKETS: u32 = 5;

/// The host's cycle and margins at a rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardTiming {
    /// Frames in one of the engine's 1 ms packets at the rate.
    pub(crate) packet: u32,
    /// Frames in one of the card's cycles: [`CYCLE_PACKETS`] packets.
    pub(crate) cycle: u32,
    /// How far ahead of the card's present frame its inputs are written,
    /// and how far behind it its outputs are read
    /// ([`CardIo::input_lead`](crate::line::CardIo::input_lead),
    /// [`CardIo::output_lag`](crate::line::CardIo::output_lag)): a cycle
    /// and two packets each way. A cycle hands programs
    /// recording frames `[c, c + cycle)` when it starts at frame `c`, up to
    /// a pass late, written by the pass before; programs playing hand over
    /// the same frames when the cycle ends, read a pass after.
    pub(crate) margin: u32,
}

impl CardTiming {
    /// At `rate` Hz (one a stream is sent at; another is taken as 48 kHz's
    /// packet).
    pub(crate) fn at(rate: u32) -> CardTiming {
        let packet = CardFormat::new(rate, 1000)
            .map(CardFormat::packet_frames)
            .unwrap_or(48);
        let cycle = CYCLE_PACKETS * packet;
        CardTiming {
            packet,
            cycle,
            margin: cycle + 2 * packet,
        }
    }
}

/// Which of the engine's passes starts one of the card's cycles. The card's
/// frame count is the line the bridge publishes, so a cycle starts on the
/// first pass at or after its first frame: up to a pass late, never early.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cycler {
    /// The first frame of the next cycle, once one has started.
    next: Option<u64>,
    /// Times the cycles were started afresh from the present frame.
    rejoined: u64,
}

impl Cycler {
    /// The card's present frame (from its line) at a pass: the first frame
    /// of the cycle to start now, if one is due. Far behind (a stall of
    /// more than four cycles) or ahead of the present (a line that moved
    /// back) the cycles start afresh from the present frame, counted.
    pub(crate) fn due(&mut self, present: f64, cycle: u32) -> Option<u64> {
        if present.is_nan() || present < 0.0 || cycle == 0 {
            return None;
        }
        let now = present as u64;
        let cycle = cycle as u64;
        let next = match self.next {
            None => now,
            Some(next) if now >= next + 4 * cycle || now + cycle < next => {
                self.rejoined += 1;
                now
            }
            Some(next) => next,
        };
        if now < next {
            self.next = Some(next);
            return None;
        }
        self.next = Some(next + cycle);
        Some(next)
    }

    /// Takes up the cycles from `next`, the first frame of the cycle after
    /// the last one started by someone else (the fallback): the next due
    /// is that, unless it is far from the present (then afresh, as
    /// [`Cycler::due`] does).
    pub(crate) fn resume(&mut self, next: u64) {
        self.next = Some(next);
    }

    /// Times the cycles were started afresh.
    #[cfg(test)]
    pub(crate) fn rejoined(&self) -> u64 {
        self.rejoined
    }
}

/// Who starts the card's cycles, and the one rule that keeps two from
/// being started at once: a cycle is started only by whoever holds the
/// **claim**, taken with a compare-exchange and never waited for (the
/// side that does not get it skips, and keeps its cycle due).
///
/// - The bridge's real-time thread starts them while it is on the card
///   ([`Handover::rt_claim`], on each tick). It says when it goes off
///   ([`Handover::rt_off`]: a park, a reattach, the end of its run), and
///   is on again from its next tick, which takes up the cycles from the
///   frame after the fallback's last ([`Handover::rt_back`]).
/// - The card's thread starts them from a timer while the real-time
///   thread is off ([`Handover::fallback_claim`]), and also, as a
///   backstop, when no tick has come for [`BACKSTOP_CYCLES`] cycles while
///   it is on (a stall of the real-time thread). It is paced by **the
///   line**, not by its timer's fires: the line the real-time thread last
///   started a cycle on (its time and frame, kept with that start), run
///   on at the card's rate. Each fire starts the next cycle once the line
///   has reached its first frame, or, more than [`FALLBACK_BEHIND`]
///   cycles behind (a fire long late), the cycle the line is in now. So
///   its cycles keep the line's frames and come one per cycle on average
///   whatever its timer's lateness, and the real-time thread, back, goes
///   on from them without a jump.
/// - Never a cycle by one side within a cycle of one by the other: the
///   real-time thread skips its tick's cycle when the fallback started
///   one less than a cycle ago, and the fallback never starts one less
///   than a cycle after the real-time thread's. Two of the fallback's are
///   at least half a cycle apart.
///
/// The clock of every time here is the bridge's local clock
/// (`paradiso::net::local_now_ns`: `CLOCK_MONOTONIC_RAW` on Linux), the
/// line's own. The card's thread's timer runs on another
/// (`CLOCK_MONOTONIC`, which NTP slews) but only wakes the fallback: what
/// it starts is read from the line, never from the timer's period, so a
/// slew moves when it wakes, not what it does.
///
/// Each start publishes its cycle's first frame before the trigger
/// ([`Claim::publish`]), so the `process` call it starts reads that
/// cycle's frame, then records its time and side after.
///
/// The claim is also the fence the card's thread waits on before it
/// frees the driving stream (the real-time side holds it while it uses
/// the stream's pointer). All atomics, sequentially consistent: no lock,
/// no memory asked for.
#[derive(Debug, Default)]
pub(crate) struct Handover {
    claim: AtomicBool,
    rt_on: AtomicBool,
    /// When the real-time thread last ticked, local ns.
    last_tick_ns: AtomicI64,
    /// When the last cycle was started, local ns, and by the fallback.
    last_start_ns: AtomicI64,
    last_by_fallback: AtomicBool,
    /// The first frame of the cycle started last.
    cycle_frame: AtomicU64,
    /// Cycles the fallback started.
    fallback_cycles: AtomicU64,
    /// The line, as of the real-time thread's last start (or the
    /// fallback's first, before any): local ns and the card's frame then.
    anchored: AtomicBool,
    anchor_ns: AtomicI64,
    anchor_frame: AtomicU64,
}

/// Cycles the fallback may lag the line by before it starts the cycle the
/// line is in rather than the next: more than a timer's lateness makes.
pub(crate) const FALLBACK_BEHIND: u64 = 2;

/// Ticks missed, in cycles, before the fallback starts cycles although
/// the real-time thread is on the card.
pub(crate) const BACKSTOP_CYCLES: i64 = 2;

/// A held claim: whoever has it may start one cycle, then says so
/// ([`Claim::started`]); dropped, it lets the claim go.
#[derive(Debug)]
pub(crate) struct Claim<'a> {
    handover: &'a Handover,
}

impl Handover {
    /// The first frame of the cycle started last.
    pub(crate) fn cycle_frame(&self) -> u64 {
        self.cycle_frame.load(Ordering::Acquire)
    }

    /// Cycles the fallback started.
    pub(crate) fn fallback_cycles(&self) -> u64 {
        self.fallback_cycles.load(Ordering::Relaxed)
    }

    /// Whether the claim is held (the card's thread waits on this,
    /// having cleared the driving stream's pointer, before it frees it).
    pub(crate) fn claimed(&self) -> bool {
        self.claim.load(Ordering::SeqCst)
    }

    fn take(&self) -> Option<Claim<'_>> {
        self.claim
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Claim { handover: self })
    }

    /// The card's rate changed (a move): the line kept is at the old rate,
    /// so it is dropped, and the fallback's next start is the line until
    /// the real-time thread starts one at the new rate.
    pub(crate) fn reanchor(&self) {
        self.anchored.store(false, Ordering::SeqCst);
    }

    /// The real-time thread is off the card from now (a park, a
    /// reattach, the end of its run): the fallback starts the cycles.
    pub(crate) fn rt_off(&self) {
        self.rt_on.store(false, Ordering::SeqCst);
    }

    /// The real-time thread ticks at `now`: it is on the card. If it was
    /// off, or the fallback started the last cycle (the real-time thread
    /// stalled), the first frame of the cycle after that one, for its
    /// [`Cycler::resume`]; `cycle` frames a cycle.
    pub(crate) fn rt_back(&self, now: i64, cycle: u32) -> Option<u64> {
        self.last_tick_ns.store(now, Ordering::SeqCst);
        let was_on = self.rt_on.swap(true, Ordering::SeqCst);
        (!was_on || self.last_by_fallback.load(Ordering::SeqCst))
            .then(|| self.cycle_frame() + u64::from(cycle))
    }

    /// The real-time thread's claim to start the cycle due at `now`: none
    /// when the fallback holds the claim, or started a cycle less than
    /// `cycle_ns` ago (the cycle stays due).
    pub(crate) fn rt_claim(&self, now: i64, cycle_ns: i64) -> Option<Claim<'_>> {
        let claim = self.take()?;
        let fallback_just_started = self.last_by_fallback.load(Ordering::SeqCst)
            && now - self.last_start_ns.load(Ordering::SeqCst) < cycle_ns;
        (!fallback_just_started).then_some(claim)
    }

    /// The fallback's claim to start a cycle at `now`, and the first
    /// frame of that cycle: only while the real-time thread is off, or has
    /// not ticked for [`BACKSTOP_CYCLES`] cycles; a cycle or more after the
    /// real-time thread's last start, half a cycle after its own; and once
    /// the line (see [`Handover`]) has reached the cycle, a card cycle
    /// being `cycle` frames, `cycle_ns` long at the card's rate, `rate`.
    /// Looked at again once the claim is held, so a tick that came
    /// meanwhile wins.
    pub(crate) fn fallback_claim(
        &self,
        now: i64,
        cycle: u32,
        cycle_ns: i64,
        rate: u32,
    ) -> Option<(Claim<'_>, u64)> {
        let due = || {
            let rt_away = !self.rt_on.load(Ordering::SeqCst)
                || now - self.last_tick_ns.load(Ordering::SeqCst) >= BACKSTOP_CYCLES * cycle_ns;
            let spacing = match self.last_by_fallback.load(Ordering::SeqCst) {
                true => cycle_ns / 2,
                false => cycle_ns,
            };
            if !rt_away || now - self.last_start_ns.load(Ordering::SeqCst) < spacing {
                return None;
            }
            let cycle = u64::from(cycle);
            let last = self.cycle_frame();
            if !self.anchored.load(Ordering::SeqCst) {
                // No line yet: the cycle after the last, which anchors it.
                return Some(last + cycle);
            }
            let elapsed = (now - self.anchor_ns.load(Ordering::SeqCst)).max(0);
            let line = self.anchor_frame.load(Ordering::SeqCst)
                + (i128::from(elapsed) * i128::from(rate) / 1_000_000_000) as u64;
            let next = last + cycle;
            match line {
                line if line < next => None,
                line if line >= next + FALLBACK_BEHIND * cycle => {
                    Some(last + (line - last) / cycle * cycle)
                }
                _ => Some(next),
            }
        };
        due()?;
        let claim = self.take()?;
        due().map(|frame| (claim, frame))
    }
}

impl Claim<'_> {
    /// The first frame of the cycle about to start: published before the
    /// trigger, so that the `process` call it starts reads it.
    pub(crate) fn publish(&self, frame: u64) {
        self.handover.cycle_frame.store(frame, Ordering::Release);
    }

    /// The real-time thread started its cycle at `now`, the line then at
    /// frame `present`: the line the fallback goes on from.
    pub(crate) fn started(self, now: i64, present: u64) {
        let handover = self.handover;
        handover.anchor_ns.store(now, Ordering::SeqCst);
        handover.anchor_frame.store(present, Ordering::SeqCst);
        handover.anchored.store(true, Ordering::SeqCst);
        handover.last_start_ns.store(now, Ordering::SeqCst);
        handover.last_by_fallback.store(false, Ordering::SeqCst);
    }

    /// The fallback started its cycle (published) at `now`. With no line
    /// yet, that cycle's first frame at `now` is the line.
    pub(crate) fn fallback_started(self, now: i64) {
        let handover = self.handover;
        if !handover.anchored.swap(true, Ordering::SeqCst) {
            handover.anchor_ns.store(now, Ordering::SeqCst);
            handover
                .anchor_frame
                .store(handover.cycle_frame(), Ordering::SeqCst);
        }
        handover.last_start_ns.store(now, Ordering::SeqCst);
        handover.last_by_fallback.store(true, Ordering::SeqCst);
        handover.fallback_cycles.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.handover.claim.store(false, Ordering::SeqCst);
    }
}

/// Where each cycle's audio goes in the card's frames, on PipeWire's data
/// thread: from the cycle's first frame while PipeWire hands over a whole
/// cycle (its graph at the card's rate), and from where the last block
/// ended while it hands over a little more or less (its converter, at
/// another rate), so that each frame is handed over once, in order, until
/// that drifts a cycle from the cycle's own frames, when it starts again
/// from them (counted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    next: Option<u64>,
    rejoined: u64,
}

impl Cursor {
    /// A block of `frames` in the cycle that started at `cycle_frame`, a
    /// cycle being `cycle` frames: the card frame it starts at.
    pub(crate) fn take(&mut self, cycle_frame: u64, frames: u32, cycle: u32) -> u64 {
        let at = match self.next {
            Some(next) if next.abs_diff(cycle_frame) <= cycle as u64 => next,
            Some(_) => {
                self.rejoined += 1;
                cycle_frame
            }
            None => cycle_frame,
        };
        self.next = Some(at + frames as u64);
        at
    }

    /// Times the blocks started again from their cycle's frames.
    #[cfg(test)]
    pub(crate) fn rejoined(&self) -> u64 {
        self.rejoined
    }
}

/// The cycle to force (`node.force-quantum`, in the graph's frames) for a
/// card at `card_rate` whose cycle is `cycle` frames, in a graph at
/// `graph_rate` (0: not known yet): the card's cycle at its own rate or
/// before the graph's is known, otherwise the nearest number of the
/// graph's frames that lasts as long, at least one (as `paradiso-cli`'s
/// `ForcedCycle`).
pub(crate) fn quantum_for(card_rate: u32, cycle: u32, graph_rate: u32) -> u32 {
    if graph_rate == 0 || graph_rate == card_rate || card_rate == 0 {
        return cycle;
    }
    let card = card_rate as u64;
    ((cycle as u64 * graph_rate as u64 + card / 2) / card).max(1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cycle_is_five_packets_and_the_margins_a_cycle_and_two() {
        assert_eq!(
            CardTiming::at(48_000),
            CardTiming {
                packet: 48,
                cycle: 240,
                margin: 336
            }
        );
        assert_eq!(CardTiming::at(44_100).cycle, 240);
        assert_eq!(CardTiming::at(96_000).cycle, 480);
        assert_eq!(CardTiming::at(192_000).margin, 960 + 384);
        // Not a rate a stream is sent at: 48 kHz's packet.
        assert_eq!(CardTiming::at(12_345).packet, 48);
    }

    /// A cycle starts on the first pass at or after its first frame, each
    /// a cycle after the last; nothing between.
    #[test]
    fn a_cycle_starts_on_the_first_pass_at_or_after_its_frame() {
        let mut cycler = Cycler::default();
        assert_eq!(cycler.due(1000.4, 240), Some(1000));
        assert_eq!(cycler.due(1048.0, 240), None);
        assert_eq!(cycler.due(1239.9, 240), None);
        assert_eq!(cycler.due(1240.0, 240), Some(1240));
        // A pass late: still that cycle, and the next keeps its frame.
        assert_eq!(cycler.due(1500.0, 240), Some(1480));
        assert_eq!(cycler.due(1719.0, 240), None);
        assert_eq!(cycler.due(1720.0, 240), Some(1720));
        assert_eq!(cycler.rejoined(), 0);
    }

    /// Up to four cycles behind, the cycles catch up one a pass; beyond,
    /// or when the line moved back, they start afresh, counted.
    #[test]
    fn far_behind_or_ahead_the_cycles_start_afresh() {
        let mut cycler = Cycler::default();
        assert_eq!(cycler.due(0.0, 100), Some(0));
        // 3.99 cycles late: caught up one a pass.
        assert_eq!(cycler.due(499.0, 100), Some(100));
        assert_eq!(cycler.due(499.0, 100), Some(200));
        assert_eq!(cycler.rejoined(), 0);
        // Four cycles late: afresh.
        assert_eq!(cycler.due(700.0, 100), Some(700));
        assert_eq!(cycler.rejoined(), 1);
        // Back by less than a cycle: waited for.
        assert_eq!(cycler.due(701.0, 100), None);
        // The line moved back more than a cycle: afresh.
        assert_eq!(cycler.due(699.0, 100), Some(699));
        assert_eq!(cycler.rejoined(), 2);
        assert_eq!(cycler.due(798.0, 100), None);
        assert_eq!(cycler.due(799.0, 100), Some(799));
        // No frame yet, or no cycle.
        assert_eq!(Cycler::default().due(-1.0, 100), None);
        assert_eq!(Cycler::default().due(f64::NAN, 100), None);
        assert_eq!(Cycler::default().due(5.0, 0), None);
    }

    /// At the card's rate a whole cycle goes at the cycle's frames; at
    /// another, block after block, until that drifts a cycle away.
    #[test]
    fn a_block_goes_at_its_cycle_or_after_the_last() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.take(1000, 240, 240), 1000);
        assert_eq!(cursor.take(1240, 240, 240), 1240);
        assert_eq!(cursor.take(1480, 240, 240), 1480);
        // A converter asking 221 then 220 frames a cycle: in order.
        let mut cursor = Cursor::default();
        let mut cycle = 0;
        let mut at = Vec::new();
        for frames in [221, 220, 221, 220] {
            at.push(cursor.take(cycle, frames, 240));
            cycle += 240;
        }
        assert_eq!(at, [0, 221, 441, 662]);
        assert_eq!(cursor.rejoined(), 0);
        // Drifted more than a cycle: from the cycle's frames again.
        let mut cursor = Cursor::default();
        cursor.take(0, 100, 240);
        assert_eq!(cursor.take(240, 100, 240), 100);
        assert_eq!(cursor.rejoined(), 0);
        assert_eq!(cursor.take(480, 100, 240), 480);
        assert_eq!(cursor.rejoined(), 1);
    }

    #[test]
    fn the_quantum_lasts_the_cards_cycle_in_the_graphs_frames() {
        assert_eq!(quantum_for(48_000, 240, 0), 240);
        assert_eq!(quantum_for(48_000, 240, 48_000), 240);
        assert_eq!(quantum_for(44_100, 240, 48_000), 261);
        assert_eq!(quantum_for(96_000, 480, 48_000), 240);
        assert_eq!(quantum_for(192_000, 1, 44_100), 1);
    }

    const CYCLE: u32 = 240;
    /// A cycle at 48 kHz, in ns.
    const CYCLE_NS: i64 = 5_000_000;

    /// While one side holds the claim, the other gets none.
    #[test]
    fn the_claim_is_one_sides_at_a_time() {
        let handover = Handover::default();
        // The fallback holds it: the real-time thread's tick gets none.
        let (held, _) = handover
            .fallback_claim(10 * CYCLE_NS, CYCLE, CYCLE_NS, 48_000)
            .unwrap();
        assert!(handover.rt_claim(10 * CYCLE_NS, CYCLE_NS).is_none());
        assert!(handover.claimed());
        drop(held);
        assert!(!handover.claimed());
        // The real-time thread holds it: the fallback gets none.
        handover.rt_back(20 * CYCLE_NS, CYCLE);
        let held = handover.rt_claim(20 * CYCLE_NS, CYCLE_NS).unwrap();
        handover.rt_off();
        assert!(handover
            .fallback_claim(30 * CYCLE_NS, CYCLE, CYCLE_NS, 48_000)
            .is_none());
        drop(held);
        assert!(handover
            .fallback_claim(30 * CYCLE_NS, CYCLE, CYCLE_NS, 48_000)
            .is_some());
    }

    /// Who started a cycle, when, and at which frame.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Start {
        at: i64,
        frame: u64,
        by_fallback: bool,
    }

    /// A run of the two sides against one line (48 kHz from frame
    /// 1,048,576 at time 0): the real-time thread on for 100 ms, off for
    /// 250 cycles (1.25 s: a remake's park), on for 100 ms; it ticks every
    /// 1 ms while on, as `PwIo::tick` does. The card's thread's timer
    /// fires on a fixed grid of half a cycle, as the host's, each fire
    /// handled up to 40 % of a cycle before or after its grid point (drawn
    /// per fire, not accumulated). Gives every start, and the line's frame against the
    /// cycle started last at the real-time thread's first tick back, and
    /// the real-time `Cycler`'s rejoins.
    fn run_with_jitter(seed: u64) -> (Vec<Start>, i64, u64) {
        const FIRST: u64 = 1_048_576;
        const OFF_FROM: i64 = 100_000_000;
        const OFF_TO: i64 = OFF_FROM + 250 * CYCLE_NS;
        const END: i64 = OFF_TO + 100_000_000;
        let line = |ns: i64| FIRST + (ns as u64) * 48_000 / 1_000_000_000;
        let rt_on = |ns: i64| !(OFF_FROM..OFF_TO).contains(&ns);
        let handover = Handover::default();
        let mut cycler = Cycler::default();
        let mut starts = Vec::new();
        let mut random = seed | 1;
        let mut jitter = move || {
            // xorshift64: up to ±40 % of a cycle.
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % 801) as i64 * CYCLE_NS / 1000 - 2 * CYCLE_NS / 5
        };
        // The host's timer: every half cycle, so that a fire late by most
        // of a cycle is made up at the next; fires that fall before the
        // last was handled are one (a timerfd's expirations coalesce).
        let half = CYCLE_NS / 2;
        let mut grid = 1;
        let mut fire = half + jitter();
        let mut gap_back = None;
        let mut was_on = true;
        for us in (0..END / 1_000).step_by(50) {
            let now = us * 1_000;
            if us % 1_000 == 0 && rt_on(now) {
                if let Some(next) = handover.rt_back(now, CYCLE) {
                    cycler.resume(next);
                    if !was_on {
                        gap_back = Some(line(now) as i64 - handover.cycle_frame() as i64);
                    }
                }
                was_on = true;
                let present = line(now);
                let mut ticked = cycler;
                if let Some(frame) = ticked.due(present as f64, CYCLE) {
                    if let Some(claim) = handover.rt_claim(now, CYCLE_NS) {
                        cycler = ticked;
                        claim.publish(frame);
                        claim.started(now, present);
                        starts.push(Start {
                            at: now,
                            frame,
                            by_fallback: false,
                        });
                    }
                } else {
                    cycler = ticked;
                }
            } else if was_on && !rt_on(now) {
                handover.rt_off();
                was_on = false;
            }
            if now >= fire {
                while fire <= now {
                    grid += 1;
                    fire = grid * half + jitter();
                }
                if let Some((claim, frame)) = handover.fallback_claim(now, CYCLE, CYCLE_NS, 48_000)
                {
                    claim.publish(frame);
                    claim.fallback_started(now);
                    starts.push(Start {
                        at: now,
                        frame,
                        by_fallback: true,
                    });
                }
            }
        }
        (
            starts,
            gap_back.expect("the real-time thread came back"),
            cycler.rejoined(),
        )
    }

    /// Over a long time off the card, with a timer that fires late or
    /// early by up to 40 % of a cycle: (a) the fallback starts one cycle a
    /// cycle on average, within 2 %; (b) no two starts are more than two
    /// cycles apart, starts by the two sides at least a cycle apart, and
    /// two of the fallback's at least half a cycle; (c) the cycle started
    /// last is within two cycles of the line when the real-time thread
    /// comes back, it goes on from it without a rejoin (the one rejoin is
    /// the first tick of all), and every start's frame is a cycle after
    /// the last's. Starts by the real-time thread alone are not held a
    /// cycle apart (its `Cycler` catches up a pass at a time); none of
    /// this run stalls it.
    #[test]
    fn the_fallback_keeps_the_lines_time_and_frames_under_a_jittery_timer() {
        for seed in [1, 7, 12_345, 0xdead_beef] {
            let (starts, gap_back, rejoined) = run_with_jitter(seed);
            // (a), over the time off but its first two cycles.
            let from = 100_000_000 + 2 * CYCLE_NS;
            let to = 100_000_000 + 250 * CYCLE_NS;
            let fallback = starts
                .iter()
                .filter(|start| start.by_fallback && (from..to).contains(&start.at))
                .count() as f64;
            let cycles = (to - from) as f64 / CYCLE_NS as f64;
            assert!(
                (fallback / cycles - 1.0).abs() <= 0.02,
                "seed {seed}: {fallback} fallback cycles in {cycles}"
            );
            // (b)
            for pair in starts.windows(2) {
                let (last, this) = (pair[0], pair[1]);
                let apart = this.at - last.at;
                assert!(
                    apart <= 2 * CYCLE_NS,
                    "seed {seed}: a gap: {last:?} {this:?}"
                );
                if last.by_fallback != this.by_fallback {
                    assert!(
                        apart >= CYCLE_NS,
                        "seed {seed}: two sides: {last:?} {this:?}"
                    );
                }
                if last.by_fallback && this.by_fallback {
                    assert!(apart >= CYCLE_NS / 2, "seed {seed}: {last:?} {this:?}");
                }
                // (c), the frames.
                assert_eq!(
                    this.frame,
                    last.frame + u64::from(CYCLE),
                    "seed {seed}: the frames jumped: {last:?} {this:?}"
                );
            }
            // (c), the handover back.
            assert!(
                (0..=2 * i64::from(CYCLE)).contains(&gap_back),
                "seed {seed}: the line is {gap_back} frames from the last cycle"
            );
            // One rejoin only: the first tick of all, whose line nothing
            // before it was on (in the host, the fallback's cycles before
            // the bridge started count from 0). None at the handover back.
            assert_eq!(rejoined, 1, "seed {seed}");
        }
    }

    /// A stall of the real-time thread that says nothing (no `rt_off`):
    /// the fallback starts nothing before two cycles without a tick, then
    /// starts the next cycle on the line; the real-time thread, ticking
    /// again, takes up from the cycle after it, and does not start one
    /// within a cycle of the fallback's.
    #[test]
    fn a_stall_unannounced_hands_over_after_two_cycles_and_back() {
        let handover = Handover::default();
        let (t0, frame) = (1_000_000_000, 1_048_576);
        handover.rt_back(t0, CYCLE);
        let claim = handover.rt_claim(t0, CYCLE_NS).unwrap();
        claim.publish(frame);
        claim.started(t0, frame);
        let stall = t0 + BACKSTOP_CYCLES * CYCLE_NS;
        assert!(handover
            .fallback_claim(stall - 1, CYCLE, CYCLE_NS, 48_000)
            .is_none());
        let (claim, started) = handover
            .fallback_claim(stall, CYCLE, CYCLE_NS, 48_000)
            .unwrap();
        assert_eq!(started, frame + u64::from(CYCLE));
        claim.publish(started);
        claim.fallback_started(stall);
        let back = stall + 1_000_000;
        assert_eq!(
            handover.rt_back(back, CYCLE),
            Some(frame + 2 * u64::from(CYCLE))
        );
        assert!(handover.rt_claim(back, CYCLE_NS).is_none());
    }

    /// A move drops the line kept at the old rate: the fallback's next
    /// start goes on from the cycle started last, and is the line.
    #[test]
    fn a_move_drops_the_line_at_the_old_rate() {
        let handover = Handover::default();
        handover.rt_back(0, CYCLE);
        let claim = handover.rt_claim(0, CYCLE_NS).unwrap();
        claim.publish(1_000);
        claim.started(0, 1_000);
        handover.rt_off();
        handover.reanchor();
        // Long after, at another rate: no jump from the old line.
        let later = 100 * CYCLE_NS;
        let (claim, started) = handover
            .fallback_claim(later, 480, 2 * CYCLE_NS, 96_000)
            .unwrap();
        assert_eq!(started, 1_480);
        claim.publish(started);
        claim.fallback_started(later);
    }
}
