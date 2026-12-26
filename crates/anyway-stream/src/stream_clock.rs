// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Recovers a stream's clock from its own packets, for a receiver that
//! cannot follow PTP (on Wi-Fi, say).
//!
//! Every packet says which sample it starts with, so the sender's rate
//! shows in how fast timestamps advance against local time. What the
//! packets cannot say is what time it is now on the sender's clock: the
//! model here sits one network delay behind it, by an amount that is
//! steady but unknown. That is enough to play a stream at a constant
//! delay; it is not enough to play it in step with other devices.
//!
//! A network can only make a packet late, never early, so the clock
//! follows the earliest arrivals: the smallest delay seen in each second.
//!
//! When the network's path itself changes, all packets come later, or
//! earlier, by the same amount from then on. A caller that says what it
//! knows of each packet ([`StreamClock::packet_heard`]) has such a step
//! told apart from a stream that began again: the clock then stays where
//! it is, and only [`StreamClock::lateness_ns`] shows the step.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::clock::{ClockModel, ClockSource};
use crate::ring::Snapshot;

/// The earliest arrival is taken over this much stream time.
const WINDOW_NS: i64 = 1_000_000_000;
/// Windows kept for the rate.
const HISTORY: usize = 120;
/// The rate is the median slope between windows this far apart, or half
/// the history when there is less: one change of path then spoils a
/// minority of the slopes, and the median ignores them.
const LAG: usize = 30;
/// Windows needed before a rate is given.
const RATE_AFTER: usize = 6;
/// Windows during which the clock takes any earlier arrival at once.
const SETTLE_WINDOWS: u32 = 5;
/// The most a rate can differ from local time.
const MAX_RATE: f64 = 500e-6;
/// The share of a window's error taken up each window...
const GAIN: f64 = 0.1;
/// ...but never more than this per window: 1 ms a minute.
const SLEW_NS: f64 = 1e6 / 60.0;
/// Holding, a tenth of that, once the rate has its full history.
const HOLD_SLEW_NS: f64 = SLEW_NS / 10.0;
/// No packet for this long, or a timestamp this far from where the last
/// one put it, and the stream is taken to have started again.
const SILENCE_NS: i64 = 2_000_000_000;
const JUMP_S: i64 = 1;
/// A smaller step shows as a second's earliest arrival this far from
/// where the clock put it: far more than a path changes by, and more than
/// the slow limit would take up in hours. This many such seconds in a row
/// and the stream is taken to have started again.
const STEP_NS: f64 = 20e6;
const STEP_WINDOWS: u32 = 3;
/// The furthest a changed path may take the arrivals from the clock's line
/// before the line is moved to them.
const MOST_SHIFT_NS: i64 = 200_000_000;
/// With the headers running on, silence up to this long is the network's:
/// the clock holds its rate through it.
pub(crate) const LONGEST_CUT_NS: i64 = 600_000_000_000;
/// Seconds over which the latest arrival is remembered.
const LATE_WINDOWS: usize = 10;

/// What a receiver knows of a packet, beyond when it came: see
/// [`StreamClock::packet_heard`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Heard {
    /// Its headers do not carry on from the packets before it: the sender
    /// restarted, or its timestamps jumped.
    pub restarted: bool,
    /// It came after some of its audio had been played.
    pub late: bool,
}

/// See the module's description.
#[derive(Debug)]
pub struct StreamClock {
    sample_rate: u32,
    hold: bool,
    /// The newest packet: its timestamp, its frame count unwrapped, and
    /// when it came.
    newest: Option<(u32, i64, i64)>,
    /// Where the current window began, in stream time.
    window_start: i64,
    /// The earliest arrival of the current window: local time less stream
    /// time, and the stream time.
    window_min: Option<(i64, i64)>,
    /// The same for the windows before it, as (stream time, offset).
    minima: VecDeque<(i64, i64)>,
    slopes: Vec<f64>,
    windows: u32,
    /// Windows in a row whose earliest arrival was a step away.
    off_windows: u32,
    /// How far behind the clock the latest packet of the current window
    /// came, and of the windows before it.
    window_late: i64,
    late: VecDeque<i64>,
    /// Local time gained per unit of stream time.
    slope: f64,
    /// The offset the model uses, at stream time anchor.
    phase: f64,
    anchor: i64,
    model: Option<ClockModel>,
    restarts: u32,
    /// The least step that is taken for one.
    step_ns: f64,
    /// The furthest `shift` may go.
    most_shift_ns: i64,
    /// Whether the caller says of each packet whether its headers run on.
    headers_told: bool,
    /// Windows to go, after the headers broke, in which a step is still the
    /// sender's.
    broke: u32,
    /// How much later than the clock's line the path now brings packets.
    shift: i64,
    /// Packets of the current window, and those that came late.
    window_packets: u32,
    window_lates: u32,
    reanchors: u32,
    /// When the first packet came since it was made or last began again.
    began: Option<i64>,
}

impl StreamClock {
    /// With hold, a change in the network's delay is followed ten times
    /// more slowly once the clock has been running two minutes.
    pub fn new(sample_rate: u32, hold: bool) -> Self {
        StreamClock {
            sample_rate,
            hold,
            newest: None,
            window_start: 0,
            window_min: None,
            minima: VecDeque::with_capacity(HISTORY),
            slopes: Vec::with_capacity(HISTORY),
            windows: 0,
            off_windows: 0,
            window_late: 0,
            late: VecDeque::with_capacity(LATE_WINDOWS),
            slope: 0.0,
            phase: 0.0,
            anchor: 0,
            model: None,
            restarts: 0,
            step_ns: STEP_NS,
            most_shift_ns: MOST_SHIFT_NS,
            headers_told: false,
            broke: 0,
            shift: 0,
            window_packets: 0,
            window_lates: 0,
            reanchors: 0,
            began: None,
        }
    }

    /// For a link with a delay of its own ([`crate::link_session`]): steps
    /// of the path from `step_ns` are told apart, and the line stays where
    /// it is through any up to `most_ns`.
    pub(crate) fn with_path_steps(mut self, step_ns: i64, most_ns: i64) -> Self {
        self.step_ns = step_ns as f64;
        self.most_shift_ns = most_ns;
        self
    }

    /// As [`StreamClock::new`] makes it, keeping the room it set aside:
    /// for a real-time thread, which must not allocate, to start over.
    pub fn reset(&mut self) {
        self.newest = None;
        self.window_start = 0;
        self.window_min = None;
        self.minima.clear();
        self.slopes.clear();
        self.windows = 0;
        self.off_windows = 0;
        self.window_late = 0;
        self.late.clear();
        self.slope = 0.0;
        self.phase = 0.0;
        self.anchor = 0;
        self.model = None;
        self.restarts = 0;
        self.headers_told = false;
        self.broke = 0;
        self.shift = 0;
        self.window_packets = 0;
        self.window_lates = 0;
        self.reanchors = 0;
        self.began = None;
    }

    /// Local time to stream time: the unwrapped RTP timestamp in
    /// nanoseconds, to be read with a [`crate::clock::MediaClock`] whose
    /// offset is zero.
    pub fn model(&self) -> Option<ClockModel> {
        self.model
    }

    /// Whether the clock has stopped jumping to earlier arrivals.
    pub fn settled(&self) -> bool {
        self.windows >= SETTLE_WINDOWS
    }

    /// How late packets have been running: the furthest behind the
    /// earliest arrivals that any came in the last ten whole seconds, in
    /// nanoseconds. What a receiver must allow for the network. A second
    /// that turned out to be a step in the stream is left out.
    pub fn lateness_ns(&self) -> i64 {
        self.late.iter().copied().max().unwrap_or(0)
    }

    /// The local time of the first packet the clock has followed since it
    /// was made, was [`StreamClock::reset`], or last took the stream to have
    /// started again.
    pub fn began_ns(&self) -> Option<i64> {
        self.began
    }

    /// How often the stream was taken to have started again.
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// How much later than the clock's line packets come since the path
    /// changed (earlier, if negative), in nanoseconds.
    pub fn path_shift_ns(&self) -> i64 {
        self.shift
    }

    /// How often the line was moved to the path's packets, keeping the
    /// rate, because they came too late to be played or too far from it.
    pub fn reanchors(&self) -> u32 {
        self.reanchors
    }

    /// Takes one received packet, with what the receiver knows of it. True
    /// when the model changed.
    ///
    /// While the headers run on, a step in the arrivals is the path's. The
    /// clock then stays as it is, so nothing is heard while the delay a
    /// receiver plays at still covers the packets. It moves to them, once
    /// and keeping its rate, only when most of them come after they were to
    /// be played, or more than 200 ms from its line. Silence is not a
    /// restart either. [`StreamClock::packet`] knows nothing of headers,
    /// and takes both for a stream that began again.
    pub fn packet_heard(&mut self, arrival_local_ns: i64, timestamp: u32, heard: Heard) -> bool {
        self.headers_told = true;
        if heard.restarted {
            self.broke = STEP_WINDOWS + 1;
        }
        self.window_packets += 1;
        self.window_lates += heard.late as u32;
        self.take(arrival_local_ns, timestamp)
    }

    /// Takes one received packet. True when the model changed.
    pub fn packet(&mut self, arrival_local_ns: i64, timestamp: u32) -> bool {
        self.headers_told = false;
        self.take(arrival_local_ns, timestamp)
    }

    /// Whether a step or a silence is the path's, not the sender's.
    fn running_on(&self) -> bool {
        self.headers_told && self.broke == 0
    }

    fn take(&mut self, arrival_local_ns: i64, timestamp: u32) -> bool {
        let rate = self.sample_rate as i64;
        let frames = match self.newest {
            Some((last_timestamp, last_frames, last_arrival)) => {
                // Arrival stamps a few microseconds apart can come out
                // reversed; that is not time running backwards.
                let waited = arrival_local_ns - last_arrival;
                let ahead = timestamp.wrapping_sub(last_timestamp) as i32 as i64;
                let expected = (waited.max(0) as i128 * rate as i128 / 1_000_000_000) as i64;
                let silence = match self.running_on() {
                    true => LONGEST_CUT_NS,
                    false => SILENCE_NS,
                };
                if waited.abs() >= silence || (ahead - expected).abs() > JUMP_S * rate {
                    self.restart();
                    timestamp as i64
                } else if ahead <= 0 {
                    return false; // a duplicate, or one that came out of order
                } else {
                    last_frames + ahead
                }
            }
            None => timestamp as i64,
        };
        let first = self.newest.is_none();
        self.newest = Some((timestamp, frames, arrival_local_ns));
        let media_ns = (frames as i128 * 1_000_000_000 / rate as i128) as i64;
        let offset = arrival_local_ns - media_ns;

        if first {
            self.began = Some(arrival_local_ns);
            self.window_start = media_ns;
            self.window_min = Some((offset, media_ns));
            self.phase = offset as f64;
            self.anchor = media_ns;
            self.publish(media_ns);
            return true;
        }
        if self.window_min.is_none_or(|(least, _)| offset < least) {
            self.window_min = Some((offset, media_ns));
        }
        let mut changed = false;
        if !self.settled() && (offset as f64) < self.predicted(media_ns) {
            self.phase = offset as f64;
            self.anchor = media_ns;
            changed = true;
        }
        self.window_late = self
            .window_late
            .max(offset - self.predicted(media_ns).round() as i64);
        if media_ns - self.window_start >= WINDOW_NS {
            if self.close_window(media_ns) {
                // A step: begin again with this packet.
                self.restart();
                return self.take(arrival_local_ns, timestamp);
            }
            changed = true;
        }
        if changed {
            self.publish(media_ns);
        }
        changed
    }

    /// The offset the model gives a stream time.
    fn predicted(&self, media_ns: i64) -> f64 {
        self.phase + self.slope * (media_ns - self.anchor) as f64
    }

    /// Ends a window. True when the stream has stepped and the clock
    /// should begin again.
    fn close_window(&mut self, media_ns: i64) -> bool {
        self.window_start = media_ns;
        let Some((least, at)) = self.window_min.take() else {
            return false;
        };
        let late = std::mem::take(&mut self.window_late);
        let packets = std::mem::take(&mut self.window_packets);
        let lates = std::mem::take(&mut self.window_lates);
        let running_on = self.running_on();
        self.broke = self.broke.saturating_sub(1);
        // Where it would have come before the path changed.
        let mut least = least - self.shift;
        if self.settled() && self.shift > 0 && lates > packets / 2 {
            self.reanchor(at);
            least += std::mem::take(&mut self.shift);
        }
        if self.settled() {
            // A whole second whose best packet is far from where the
            // clock put it is no change of path. Leave it out of the
            // clock, and if it goes on, start again.
            let step = least as f64 - self.predicted(at);
            if step.abs() > self.step_ns {
                self.off_windows += 1;
                if self.off_windows < STEP_WINDOWS {
                    return false;
                }
                if !running_on {
                    return true;
                }
                // The path's: the line stays, and what follows is judged
                // by where the path was.
                self.off_windows = 0;
                self.shift += step.round() as i64;
                least -= step.round() as i64;
                if self.shift.abs() > self.most_shift_ns || lates > packets / 2 {
                    self.reanchor(at);
                    least += std::mem::take(&mut self.shift);
                }
            }
            self.off_windows = 0;
            let slew = if self.hold && self.minima.len() == HISTORY {
                HOLD_SLEW_NS
            } else {
                SLEW_NS
            };
            let predicted = self.predicted(at);
            self.phase = predicted + (GAIN * (least as f64 - predicted)).clamp(-slew, slew);
            self.anchor = at;
        }
        self.windows += 1;
        if self.late.len() == LATE_WINDOWS {
            self.late.pop_front();
        }
        self.late.push_back(late);
        if self.minima.len() == HISTORY {
            self.minima.pop_front();
        }
        self.minima.push_back((at, least));

        let count = self.minima.len();
        if count >= RATE_AFTER {
            // Re-anchor first, so a new rate bends the line at this point
            // rather than swinging it about an old one.
            self.phase = self.predicted(media_ns);
            self.anchor = media_ns;
            let lag = LAG.min(count / 2);
            self.slopes.clear();
            for index in 0..count - lag {
                let (from, low) = self.minima[index];
                let (to, high) = self.minima[index + lag];
                self.slopes.push((high - low) as f64 / (to - from) as f64);
            }
            self.slopes.sort_unstable_by(f64::total_cmp);
            self.slope = self.slopes[self.slopes.len() / 2].clamp(-MAX_RATE, MAX_RATE);
        }
        false
    }

    /// Moves the line, and its history with it, to where the path now
    /// brings packets.
    fn reanchor(&mut self, at: i64) {
        self.phase = self.predicted(at) + self.shift as f64;
        self.anchor = at;
        for (_, offset) in &mut self.minima {
            *offset += self.shift;
        }
        self.reanchors += 1;
    }

    fn publish(&mut self, media_ns: i64) {
        self.model = Some(ClockModel {
            local_ref: media_ns + self.predicted(media_ns).round() as i64,
            ptp_ref: media_ns,
            drift: 1.0 / (1.0 + self.slope) - 1.0,
        });
    }

    fn restart(&mut self) {
        self.newest = None;
        self.window_min = None;
        self.minima.clear();
        self.windows = 0;
        self.off_windows = 0;
        self.window_late = 0;
        self.late.clear();
        self.slope = 0.0;
        self.shift = 0;
        self.window_packets = 0;
        self.window_lates = 0;
        self.restarts += 1;
    }
}

/// In [`SharedStreamClock::began`]: not said.
const NOT_SAID: i64 = i64::MIN;

/// A [`StreamClock`]'s model, for the threads that play the stream: read
/// without waiting, written by the one thread that receives packets.
pub struct SharedStreamClock {
    model: Snapshot<4>,
    /// [`StreamClock::began_ns`], or `NOT_SAID`.
    began: AtomicI64,
}

impl SharedStreamClock {
    /// A clock with no model: [`ClockSource::clock`] gives `None` until one
    /// is published.
    pub fn new() -> Self {
        SharedStreamClock {
            model: Snapshot::new(ClockModel::to_words(None)),
            began: AtomicI64::new(NOT_SAID),
        }
    }

    /// Call from one thread only. A model alone does not say since when the
    /// clock has followed its stream ([`ClockSource::began_ns`]): use
    /// [`SharedStreamClock::publish_from`] for a [`StreamClock`]'s.
    pub fn publish(&self, model: Option<ClockModel>) {
        self.began.store(NOT_SAID, Ordering::SeqCst);
        self.model.write(ClockModel::to_words(model));
    }

    /// Publishes `clock`'s model, and since when it has followed its stream.
    /// Call from the thread that calls [`SharedStreamClock::publish`].
    pub fn publish_from(&self, clock: &StreamClock) {
        let began = clock.began_ns().unwrap_or(NOT_SAID);
        // Before the model, so that a new one is never taken for an old one.
        self.began.store(began, Ordering::SeqCst);
        self.model.write(ClockModel::to_words(clock.model()));
    }
}

impl Default for SharedStreamClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSource for SharedStreamClock {
    fn clock(&self) -> Option<ClockModel> {
        ClockModel::from_words(self.model.read())
    }

    fn try_clock(&self) -> Option<Option<ClockModel>> {
        self.model.try_read().map(ClockModel::from_words)
    }

    fn began_ns(&self) -> Option<i64> {
        let began = self.began.load(Ordering::SeqCst);
        (began != NOT_SAID).then_some(began)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::MediaClock;

    const RATE: u32 = 48_000;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// A sender whose clock runs ppm fast of local time, and a path
    /// that delivers its 1 ms packets in order: most a little late, one in
    /// five up to jitter_ns late, each behind the one before.
    struct Path {
        ppm: f64,
        base_ns: i64,
        jitter_ns: i64,
        loss: f64,
        first: u32,
        rng: Lcg,
        last_arrival: i64,
    }

    impl Path {
        fn new(ppm: f64) -> Self {
            Path {
                ppm,
                base_ns: 2_000_000,
                jitter_ns: 8_000_000,
                loss: 0.0,
                first: 1_000_000,
                rng: Lcg(7),
                last_arrival: i64::MIN,
            }
        }
        fn sent_ns(&self, k: u64) -> i64 {
            (k as f64 * 1e6 / (1.0 + self.ppm * 1e-6)).round() as i64
        }
        fn timestamp(&self, k: u64) -> u32 {
            self.first.wrapping_add((k * 48) as u32)
        }
        /// When packet k arrives, or None if it is lost.
        fn arrival(&mut self, k: u64) -> Option<i64> {
            let wide = self.rng.next() < 0.2;
            let span = if wide {
                self.jitter_ns
            } else {
                self.jitter_ns / 8
            };
            let delay = self.base_ns + (self.rng.next() * span as f64) as i64;
            let lost = self.rng.next() < self.loss;
            if lost {
                return None;
            }
            let arrival = (self.sent_ns(k) + delay).max(self.last_arrival);
            self.last_arrival = arrival;
            Some(arrival)
        }
        /// The sender's stream time at a local time.
        fn true_ns(&self, local_ns: i64) -> i64 {
            (self.first as f64 * 1e9 / RATE as f64 + local_ns as f64 * (1.0 + self.ppm * 1e-6))
                .round() as i64
        }
        fn error_ns(&self, clock: &StreamClock, local_ns: i64) -> i64 {
            clock.model().unwrap().ptp_ns(local_ns) - self.true_ns(local_ns)
        }
    }

    /// Feeds packets from..to and returns the last arrival time.
    fn run(clock: &mut StreamClock, path: &mut Path, from: u64, to: u64) -> i64 {
        let mut last = 0;
        for k in from..to {
            if let Some(arrival) = path.arrival(k) {
                clock.packet(arrival, path.timestamp(k));
                last = arrival;
            }
        }
        last
    }

    #[test]
    fn recovers_a_50_ppm_rate_difference() {
        let mut path = Path::new(50.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 60_000);
        for second in 60..120 {
            run(&mut clock, &mut path, second * 1000, (second + 1) * 1000);
            let drift = clock.model().unwrap().drift;
            assert!((drift - 50e-6).abs() < 5e-6, "drift {drift} at {second} s");
        }
    }

    #[test]
    fn a_burst_does_not_move_the_clock() {
        let mut clean = Path::new(20.0);
        let mut plain = StreamClock::new(RATE, false);
        let end = run(&mut plain, &mut clean, 0, 32_000);

        let mut path = Path::new(20.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 30_000);
        // Fifty packets held 50 ms and delivered together.
        let release = path.sent_ns(30_000) + 50_000_000 + path.base_ns;
        for k in 30_000..30_050 {
            let _ = path.arrival(k);
            clock.packet(release, path.timestamp(k));
        }
        path.last_arrival = release;
        run(&mut clock, &mut path, 30_050, 32_000);

        let moved = clock.model().unwrap().ptp_ns(end) - plain.model().unwrap().ptp_ns(end);
        assert!(moved.abs() < 50_000, "moved {moved} ns");
    }

    #[test]
    fn the_delay_holds_over_ten_minutes() {
        let mut path = Path::new(30.0);
        path.loss = 0.01;
        let mut clock = StreamClock::new(RATE, false);
        let (mut low, mut high) = (i64::MAX, i64::MIN);
        for second in 0..600u64 {
            let at = run(&mut clock, &mut path, second * 1000, (second + 1) * 1000);
            if second >= 60 {
                let error = path.error_ns(&clock, at);
                low = low.min(error);
                high = high.max(error);
            }
        }
        assert!(clock.settled());
        assert!(
            high - low < 300_000,
            "the delay moved over {} ns",
            high - low
        );
    }

    /// How far the clock moved in the minute after the path grew 5 ms
    /// longer, three minutes in.
    fn moved_after_a_path_change(hold: bool) -> i64 {
        let mut path = Path::new(10.0);
        let mut clock = StreamClock::new(RATE, hold);
        let at = run(&mut clock, &mut path, 0, 180_000);
        let before = path.error_ns(&clock, at);
        path.base_ns += 5_000_000;
        let at = run(&mut clock, &mut path, 180_000, 240_000);
        before - path.error_ns(&clock, at)
    }

    #[test]
    fn a_path_change_is_followed_slowly() {
        let moved = moved_after_a_path_change(false);
        assert!((800_000..=1_050_000).contains(&moved), "moved {moved} ns");
    }

    #[test]
    fn hold_follows_a_path_change_ten_times_more_slowly() {
        let moved = moved_after_a_path_change(true);
        assert!((80_000..=105_000).contains(&moved), "moved {moved} ns");
    }

    #[test]
    fn late_first_packets_do_not_set_the_delay() {
        let mut path = Path::new(0.0);
        path.base_ns = 40_000_000;
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 200);
        path.base_ns = 2_000_000;
        path.last_arrival = i64::MIN;
        let at = run(&mut clock, &mut path, 200, 5_200);
        // The model sits one path delay behind the sender.
        let error = path.error_ns(&clock, at) + 2_000_000;
        assert!(error.abs() < 1_000_000, "off by {error} ns");
    }

    #[test]
    fn timestamp_wrap_is_not_a_restart() {
        let mut path = Path::new(0.0);
        path.first = u32::MAX - 48_000;
        let mut clock = StreamClock::new(RATE, false);
        let at = run(&mut clock, &mut path, 0, 10_000);
        assert_eq!(clock.restarts(), 0);
        let error = path.error_ns(&clock, at) + path.base_ns;
        assert!(error.abs() < 300_000, "off by {error} ns");
        // Read as an RTP timestamp, the model's time has wrapped with the
        // stream's: at the last arrival it is past that packet's timestamp
        // by no more than the packet was delayed.
        let media = MediaClock {
            sample_rate: RATE,
            offset: 0,
        };
        let now = media.timestamp_at(clock.model().unwrap().ptp_ns(at));
        let past = now.wrapping_sub(path.timestamp(9_999)) as i32;
        assert!((0..480).contains(&past), "{past} frames past");
    }

    #[test]
    fn a_new_timestamp_base_restarts_once() {
        let mut path = Path::new(0.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 10_000);
        path.first = path.first.wrapping_add(900_000_000);
        let at = run(&mut clock, &mut path, 10_000, 20_000);
        assert_eq!(clock.restarts(), 1);
        let error = path.error_ns(&clock, at) + path.base_ns;
        assert!(error.abs() < 300_000, "off by {error} ns");
    }

    #[test]
    fn a_ten_second_silence_restarts_once() {
        let mut path = Path::new(0.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 10_000);
        let at = run(&mut clock, &mut path, 20_000, 30_000);
        assert_eq!(clock.restarts(), 1);
        let error = path.error_ns(&clock, at) + path.base_ns;
        assert!(error.abs() < 300_000, "off by {error} ns");
    }

    #[test]
    fn duplicates_and_reordered_packets_are_ignored() {
        let mut clean = Path::new(25.0);
        let mut plain = StreamClock::new(RATE, false);
        let end = run(&mut plain, &mut clean, 0, 20_000);

        let mut path = Path::new(25.0);
        let mut clock = StreamClock::new(RATE, false);
        for k in 0..20_000u64 {
            let arrival = path.arrival(k).unwrap();
            clock.packet(arrival, path.timestamp(k));
            // Again, and the one before it once more.
            assert!(!clock.packet(arrival, path.timestamp(k)));
            if k > 0 {
                assert!(!clock.packet(arrival, path.timestamp(k - 1)));
            }
        }
        assert_eq!(clock.restarts(), 0);
        assert_eq!(clock.model(), plain.model());
        let _ = end;
    }

    #[test]
    fn a_local_time_jump_is_a_restart_not_drift() {
        let mut path = Path::new(0.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 20_000);
        for k in 20_000..40_000u64 {
            let arrival = path.arrival(k).unwrap() + 5_000_000_000;
            clock.packet(arrival, path.timestamp(k));
        }
        assert_eq!(clock.restarts(), 1);
        assert!(clock.model().unwrap().drift.abs() < 100e-6);
    }

    /// Runs 20 s, moves the stream's timestamps by `frames`, runs 10 s
    /// more, and returns the clock and how far it then is from the path.
    fn after_a_timestamp_step(frames: i32) -> (StreamClock, i64) {
        let mut path = Path::new(15.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 20_000);
        path.first = path.first.wrapping_add(frames as u32);
        let at = run(&mut clock, &mut path, 20_000, 30_000);
        let error = path.error_ns(&clock, at) + path.base_ns;
        (clock, error)
    }

    #[test]
    fn a_timestamp_step_under_a_second_restarts_the_clock() {
        for frames in [-24_000, -4_800, 4_800, 24_000] {
            let (clock, error) = after_a_timestamp_step(frames);
            assert_eq!(clock.restarts(), 1, "a step of {frames} frames");
            assert!(error.abs() < 300_000, "{frames} frames: off by {error} ns");
        }
    }

    #[test]
    fn a_local_time_step_under_a_second_restarts_the_clock() {
        let mut path = Path::new(15.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 20_000);
        let mut at = 0;
        for k in 20_000..30_000u64 {
            at = path.arrival(k).unwrap();
            clock.packet(at + 500_000_000, path.timestamp(k));
        }
        assert_eq!(clock.restarts(), 1);
        let error =
            clock.model().unwrap().ptp_ns(at + 500_000_000) - path.true_ns(at) + path.base_ns;
        assert!(error.abs() < 300_000, "off by {error} ns");
    }

    #[test]
    fn a_slower_path_is_followed_not_restarted() {
        // 5 ms more is a change of path, to be followed slowly; it is not
        // a new stream.
        let mut path = Path::new(15.0);
        let mut clock = StreamClock::new(RATE, false);
        run(&mut clock, &mut path, 0, 20_000);
        path.base_ns += 5_000_000;
        run(&mut clock, &mut path, 20_000, 40_000);
        assert_eq!(clock.restarts(), 0);
    }

    #[test]
    fn an_arrival_a_nanosecond_early_is_not_a_restart() {
        let mut path = Path::new(15.0);
        let mut clock = StreamClock::new(RATE, false);
        let at = run(&mut clock, &mut path, 0, 10_000);
        // Two packets microseconds apart, their arrival stamps reversed.
        clock.packet(at - 1, path.timestamp(10_000));
        run(&mut clock, &mut path, 10_001, 12_000);
        assert_eq!(clock.restarts(), 0);
        assert!(clock.settled());
    }

    #[test]
    fn lateness_is_how_far_behind_the_latest_packets_run() {
        let mut path = Path::new(15.0);
        let mut clock = StreamClock::new(RATE, false);
        assert_eq!(clock.lateness_ns(), 0);
        run(&mut clock, &mut path, 0, 20_000);
        // The path's packets come up to 8 ms after the earliest.
        let late = clock.lateness_ns();
        assert!((6_000_000..8_500_000).contains(&late), "{late} ns");
    }

    const ON: Heard = Heard {
        restarted: false,
        late: false,
    };

    /// Feeds packets from..to as a receiver hears them; those that come
    /// more than `delay_ns` behind the clock are late.
    fn hear(clock: &mut StreamClock, path: &mut Path, from: u64, to: u64, delay_ns: i64) -> i64 {
        let mut last = 0;
        for k in from..to {
            let Some(arrival) = path.arrival(k) else {
                continue;
            };
            let late = clock.model().is_some_and(|model| {
                let media = (path.first as i64 + k as i64 * 48) * 1_000_000_000 / RATE as i64;
                model.ptp_ns(arrival) - media > delay_ns
            });
            clock.packet_heard(arrival, path.timestamp(k), Heard { late, ..ON });
            last = arrival;
        }
        last
    }

    #[test]
    fn a_path_60_ms_longer_and_back_leaves_the_clock_alone() {
        let mut path = Path::new(20.0);
        let mut clock = StreamClock::new(RATE, false);
        let at = hear(&mut clock, &mut path, 0, 60_000, 250_000_000);
        let before = path.error_ns(&clock, at);
        path.base_ns += 60_000_000;
        let at = hear(&mut clock, &mut path, 60_000, 120_000, 250_000_000);
        assert!((path.error_ns(&clock, at) - before).abs() < 1_000_000);
        assert!((clock.path_shift_ns() - 60_000_000).abs() < 1_000_000);
        // What a receiver must allow for says so.
        assert!(clock.lateness_ns() > 60_000_000);
        path.base_ns -= 60_000_000;
        path.last_arrival = i64::MIN;
        let at = hear(&mut clock, &mut path, 120_000, 180_000, 250_000_000);
        assert!((path.error_ns(&clock, at) - before).abs() < 1_500_000);
        assert!(clock.path_shift_ns().abs() < 1_500_000);
        assert_eq!((clock.restarts(), clock.reanchors()), (0, 0));
        assert!((clock.model().unwrap().drift - 20e-6).abs() < 5e-6);
    }

    #[test]
    fn a_longer_path_that_makes_audio_late_moves_the_clock_once() {
        let mut path = Path::new(20.0);
        let mut clock = StreamClock::new(RATE, false);
        let at = hear(&mut clock, &mut path, 0, 60_000, 30_000_000);
        let before = path.error_ns(&clock, at);
        path.base_ns += 60_000_000;
        let at = hear(&mut clock, &mut path, 60_000, 120_000, 30_000_000);
        let moved = before - path.error_ns(&clock, at);
        assert!((moved - 60_000_000).abs() < 1_000_000, "moved {moved}");
        assert_eq!((clock.restarts(), clock.reanchors()), (0, 1));
        assert!((clock.model().unwrap().drift - 20e-6).abs() < 5e-6);
    }

    #[test]
    fn a_path_far_longer_moves_the_clock_once() {
        let mut path = Path::new(0.0);
        let mut clock = StreamClock::new(RATE, false);
        hear(&mut clock, &mut path, 0, 20_000, i64::MAX);
        path.base_ns += 400_000_000;
        hear(&mut clock, &mut path, 20_000, 60_000, i64::MAX);
        assert_eq!((clock.restarts(), clock.reanchors()), (0, 1));
        assert_eq!(clock.path_shift_ns(), 0);
    }

    #[test]
    fn a_step_after_the_headers_broke_is_the_senders() {
        let mut path = Path::new(15.0);
        let mut clock = StreamClock::new(RATE, false);
        hear(&mut clock, &mut path, 0, 20_000, i64::MAX);
        path.first = path.first.wrapping_add(4_800);
        let arrival = path.arrival(20_000).unwrap();
        let restarted = Heard {
            restarted: true,
            late: false,
        };
        clock.packet_heard(arrival, path.timestamp(20_000), restarted);
        let at = hear(&mut clock, &mut path, 20_001, 30_000, i64::MAX);
        assert_eq!((clock.restarts(), clock.reanchors()), (1, 0));
        let error = path.error_ns(&clock, at) + path.base_ns;
        assert!(error.abs() < 300_000, "off by {error} ns");
    }

    #[test]
    fn a_line_cut_for_half_a_minute_does_not_restart_it() {
        let mut path = Path::new(40.0);
        let mut clock = StreamClock::new(RATE, false);
        let at = hear(&mut clock, &mut path, 0, 60_000, i64::MAX);
        let before = path.error_ns(&clock, at);
        let at = hear(&mut clock, &mut path, 90_000, 100_000, i64::MAX);
        assert_eq!(clock.restarts(), 0);
        let moved = path.error_ns(&clock, at) - before;
        assert!(moved.abs() < 500_000, "moved {moved}");
    }

    /// Arrivals of a real stream: every tenth packet of 150 s of a 48 kHz
    /// stream in 1 ms packets, from another computer's own crystal, over
    /// Wi-Fi, stamped as they were read on 2026-12-22. Each is how much
    /// later, in microseconds, it came than the one before it, less 10 ms.
    fn real_arrivals() -> Vec<(i64, u32)> {
        let bytes = include_bytes!("testdata/wifi-arrivals.i16le");
        let mut late = 0i64;
        let mut all = Vec::new();
        for (index, change) in bytes.chunks(2).enumerate() {
            let change = i16::from_le_bytes([change[0], change[1]]);
            // i16::MIN stands for one that was lost.
            if change != i16::MIN {
                late += i64::from(change) * 1_000;
                all.push((
                    5_000_000_000 + index as i64 * 10_000_000 + late,
                    (index as u32 * 480).wrapping_add(u32::MAX - 1_000_000),
                ));
            }
        }
        all
    }

    #[test]
    fn on_a_real_sender_a_longer_path_changes_nothing_that_is_heard() {
        let arrivals = real_arrivals();
        assert!(arrivals.len() > 14_900);
        // 60 ms longer from 70 s to 110 s.
        let stepped = |arrival: i64, first: i64| {
            let longer = (70_000_000_000..110_000_000_000).contains(&(arrival - first));
            arrival + 60_000_000 * i64::from(longer)
        };
        let first = arrivals[0].0;
        let mut plain = StreamClock::new(RATE, false);
        let mut clock = StreamClock::new(RATE, false);
        let mut before = StreamClock::new(RATE, false);
        for &(arrival, timestamp) in &arrivals {
            plain.packet_heard(arrival, timestamp, ON);
            clock.packet_heard(stepped(arrival, first), timestamp, ON);
            before.packet(stepped(arrival, first), timestamp);
            // What is played at this moment, with and without the step.
            if arrival - first > 10_000_000_000 {
                let ptp = |clock: &StreamClock| clock.model().unwrap().ptp_ns(arrival);
                let apart = ptp(&clock) - ptp(&plain);
                assert!(apart.abs() < 1_500_000, "{apart} ns at {arrival}");
            }
        }
        assert_eq!((clock.restarts(), clock.reanchors()), (0, 0));
        // This sender's crystal ran about 16 ppm faster than this machine's.
        let drift = clock.model().unwrap().drift * 1e6;
        assert!((8.0..25.0).contains(&drift), "{drift} ppm");
        assert_eq!(before.restarts(), 2, "as it was up to 0.1.0-beta.7");
    }

    #[test]
    fn a_clock_says_since_when_it_follows_its_stream() {
        let shared = SharedStreamClock::new();
        let mut clock = StreamClock::new(RATE, false);
        assert_eq!((clock.began_ns(), shared.began_ns()), (None, None));
        for n in 0..500 {
            clock.packet(7_000 + n * 1_000_000, n as u32 * 48);
        }
        shared.publish_from(&clock);
        assert_eq!(shared.began_ns(), Some(7_000));
        assert_eq!(shared.clock(), clock.model());
        // Three seconds of silence, and it begins again.
        clock.packet(3_500_000_000, 500 * 48);
        shared.publish_from(&clock);
        assert_eq!(shared.began_ns(), Some(3_500_000_000));
        shared.publish(clock.model());
        assert_eq!(shared.began_ns(), None, "a model does not say");
        clock.reset();
        assert_eq!(clock.began_ns(), None);
    }

    #[test]
    fn a_published_model_is_read_back_exactly() {
        use crate::clock::ClockSource;
        let shared = SharedStreamClock::new();
        assert_eq!(shared.clock(), None);
        assert_eq!(shared.try_clock(), Some(None));
        let model = ClockModel {
            local_ref: -5_000_000_123,
            ptp_ref: -77,
            drift: -37e-6,
        };
        shared.publish(Some(model));
        assert_eq!(shared.clock(), Some(model));
        assert_eq!(shared.try_clock(), Some(Some(model)));
        shared.publish(None);
        assert_eq!(shared.clock(), None);
    }

    #[test]
    fn the_first_packet_gives_a_model() {
        let mut clock = StreamClock::new(RATE, false);
        assert_eq!(clock.model(), None);
        assert!(clock.packet(5_000, 480));
        let model = clock.model().unwrap();
        assert_eq!(model.ptp_ns(5_000), 10_000_000);
        assert_eq!(model.drift, 0.0);
        assert!(!clock.settled());
    }

    #[test]
    fn a_clock_reset_is_as_new_and_follows_the_same_packets_the_same_way() {
        let feed = |clock: &mut StreamClock, from: i64| {
            for n in 0..20_000i64 {
                let timestamp = (n * 48) as u32;
                clock.packet(from + n * 1_000_000 + (n % 7) * 10_000, timestamp);
            }
        };
        let mut fresh = StreamClock::new(48_000, false);
        feed(&mut fresh, 5_000_000_000);
        let mut used = StreamClock::new(48_000, false);
        feed(&mut used, 1_000_000_000);
        used.reset();
        assert_eq!(used.model(), None);
        assert_eq!(used.restarts(), 0);
        feed(&mut used, 5_000_000_000);
        assert_eq!(used.model(), fresh.model());
        assert_eq!(used.settled(), fresh.settled());
    }
}
