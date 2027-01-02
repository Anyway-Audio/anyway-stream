// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The one line of time all tracks lie on, and where a stream's audio goes
//! on it.
//!
//! A position is a frame of a track, from 0 where the recording begins. The
//! line is the streams' common clock (PTP), where there is one, else this
//! computer's. A stream timed by the common clock says in its timestamps
//! where each sample belongs, so its place is exact. A stream that is not is
//! placed once by when its packets come, and from then on its samples follow
//! each other as they were sent.

use std::sync::Arc;

use anyway_stream::clock::{ClockModel, ClockSource, MediaClock};

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// A step of the clock that is no steering: the recording goes on as if it
/// had not been, or tracks would jump by it.
const STEP_NS: i64 = 20_000_000;

pub(super) struct Line {
    clock: Option<Arc<dyn ClockSource>>,
    held: Option<ClockModel>,
    /// The last time asked: local, and on the line.
    last: Option<(i64, i64)>,
    /// How many of these a second the start is counted in: every rate is a
    /// multiple, so position 0 is a whole frame of every track.
    unit: u32,
    /// Where position 0 is, in units since the clock's epoch.
    start: i64,
}

impl Line {
    pub fn new(clock: Option<Arc<dyn ClockSource>>, rates: impl Iterator<Item = u32>) -> Line {
        Line {
            clock,
            held: None,
            last: None,
            unit: rates.fold(0, gcd).max(1),
            start: 0,
        }
    }

    /// The time on the line at `local`, and by how much its clock was
    /// stepped since it was last asked, if it was.
    pub fn time(&mut self, local: i64) -> (i64, Option<i64>) {
        if let Some(clock) = &self.clock {
            self.held = clock.clock().or(self.held);
        }
        let time = match (&self.clock, self.held) {
            (Some(_), Some(model)) => model.ptp_ns(local),
            _ => local,
        };
        let step = self
            .last
            .map(|(was_local, was)| (time - was) - (local - was_local))
            .filter(|step| step.abs() > STEP_NS);
        self.last = Some((local, time));
        if let Some(step) = step {
            self.start += units(step, self.unit);
        }
        (time, step)
    }

    /// The recording begins at `time`.
    pub fn begin(&mut self, time: i64) {
        self.start = units(time, self.unit);
    }

    /// The frame since the epoch that is position 0, at `rate`.
    pub fn first(&self, rate: u32) -> i64 {
        self.start * i64::from(rate / self.unit)
    }

    /// The position current at `time`.
    pub fn position(&self, rate: u32, time: i64) -> i64 {
        units(time, rate) - self.first(rate)
    }

    /// The length of `units` of the line in frames.
    pub fn frames(&self, rate: u32, units: i64) -> i64 {
        units * i64::from(rate / self.unit)
    }

    /// The units that hold `frames`, rounded up.
    pub fn units_for(&self, rate: u32, frames: i64) -> i64 {
        let each = i64::from(rate / self.unit).max(1);
        frames.div_euclid(each) + i64::from(frames.rem_euclid(each) != 0)
    }

    pub fn unit(&self) -> u32 {
        self.unit
    }
}

fn units(ns: i64, a_second: u32) -> i64 {
    MediaClock {
        sample_rate: a_second,
        offset: 0,
    }
    .frame(ns)
}

/// Where a stream not timed by the common clock lies on the line, from when
/// its packets come: the packet that was quickest on its way over
/// [`Arrival::LONG_NS`] says it.
#[derive(Default)]
pub(super) struct Arrival {
    began: Option<i64>,
    /// The first timestamp's distance from the line, and the furthest any
    /// later one was ahead of it, in frames.
    first: u32,
    ahead: i32,
}

impl Arrival {
    pub const LONG_NS: i64 = 1_000_000_000;

    pub fn forget(&mut self) {
        *self = Arrival::default();
    }

    /// The newest packet of the stream began at timestamp `newest` when
    /// frame `frame` of the line's clock was current, at `local`.
    pub fn heard(&mut self, newest: u32, frame: i64, local: i64) {
        let offset = newest.wrapping_sub(frame as u32);
        if self.began.is_none() {
            self.began = Some(local);
            self.first = offset;
        }
        self.ahead = self.ahead.max(offset.wrapping_sub(self.first) as i32);
    }

    /// What to add to a frame of the line's clock to get the stream's
    /// timestamp, once heard for long enough.
    pub fn offset(&self, local: i64) -> Option<u32> {
        let long = local - self.began? >= Self::LONG_NS;
        self.so_far().filter(|_| long)
    }

    /// The same by what was heard until now, if anything was.
    pub fn so_far(&self) -> Option<u32> {
        self.began?;
        Some(self.first.wrapping_add(self.ahead as u32))
    }
}

/// One gap: silence in place of audio that is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Gap {
    pub at: i64,
    pub frames: i64,
    pub why: Why,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    /// Not received.
    Missing,
    /// Nothing had come from the stream yet.
    NotYetThere,
    /// Its timestamps cannot be read: its description is waited for.
    Held,
    /// The disk took the audio before it too slowly.
    SlowDisk,
    /// The disk refused it.
    DiskError,
}

impl Why {
    pub fn text(self) -> &'static str {
        match self {
            Why::Missing => "not received",
            Why::NotYetThere => "the stream had not begun",
            Why::Held => "the stream's timestamps did not fit its description",
            Why::SlowDisk => "the disk was too slow",
            Why::DiskError => "the disk did not take it",
        }
    }
}

/// Puts stretches of silence that touch together, and says each when it is
/// over.
#[derive(Default)]
pub(super) struct Silences {
    open: Option<Gap>,
}

impl Silences {
    /// Silence at `gap`: the stretch before it, if it is over by this.
    pub fn silent(&mut self, gap: Gap) -> Option<Gap> {
        if gap.frames <= 0 {
            return None;
        }
        match &mut self.open {
            Some(open) if open.at + open.frames == gap.at && open.why == gap.why => {
                open.frames += gap.frames;
                None
            }
            _ => self.open.replace(gap),
        }
    }

    pub fn close(&mut self) -> Option<Gap> {
        self.open.take()
    }

    pub fn open(&self) -> Option<&Gap> {
        self.open.as_ref()
    }
}
