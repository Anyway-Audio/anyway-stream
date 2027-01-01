// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One stream of a recording: what its session receives, brought to its
//! place on the line and handed to the disk.
//!
//! What has come is taken at once. A hole in it is waited for, for
//! [`WAIT_NS`]: a packet that comes late, or by the slower of two paths, is
//! put into its place. Then it is a gap.

use anyway_stream::delivery::FrameState;
use anyway_stream::net::local_now_ns;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::receive_session::{ReceiveSession, Timing};
use anyway_stream::ring::RingReader;

use super::disk::{Disk, Message};
use super::line::{Arrival, Gap, Line, Silences, Why};
use super::names::{at_text, long_text};
use super::wav;

/// How long a hole is waited for.
pub(super) const WAIT_NS: i64 = 1_200_000_000;
/// The same while the stream's timestamps are not to be read (its sender
/// restarted, and its description or its place is waited for).
const HELD_NS: i64 = 2_400_000_000;
/// How far behind a session is told it is read: it keeps twice this.
pub(super) const BEHIND_NS: i64 = 1_500_000_000;
/// A place found again this close to the old one is the old one: the
/// sender's timestamps went on, and what differs is the network's doing.
const SAME_NS: i64 = 20_000_000;
/// Timestamps that jumped by more than this at a restart, or by more than a
/// packet's length, against when the packets come: it is noted. Less is not
/// told from the network's doing.
const JUMP_NS: i64 = 2_000_000;
/// A sender's clock may be this much ahead of the line's.
const EARLY_NS: i64 = 10_000_000;

/// How far the timestamp `a` is ahead of `b`.
fn apart(a: u32, b: u32) -> i64 {
    i64::from(a.wrapping_sub(b) as i32)
}

fn frames_of(ns: i64, rate: u32) -> i64 {
    (i128::from(ns) * i128::from(rate) / 1_000_000_000) as i64
}

pub(super) struct Track {
    /// As people are told it.
    pub name: String,
    pub rate: u32,
    channels: usize,
    /// It comes as 32-bit float, and is kept as that.
    pub float: bool,
    one_file: bool,
    index: usize,
    packet_frames: u32,
    pub session: ReceiveSession,
    reader: RingReader,
    restarts: u64,
    /// Timed by the line's own clock; else placed by when its packets come.
    common: bool,
    /// What to add to a frame of the line's clock for the stream's timestamp.
    offset: Option<u32>,
    /// Its place is to be found (again).
    placing: bool,
    arrival: Arrival,
    /// How far a stream with a clock of its own has run ahead of the line.
    ahead: i64,
    /// Timed by the common clock: how far its timestamps are ahead of when
    /// its packets come (below 0: the network's delay), last measured.
    lead: Option<i64>,
    /// Its sender restarted, the track having come to here, and whether its
    /// timestamps jumped is being measured.
    restarted: Option<i64>,
    /// What is to be noted of that, and where.
    note: Option<(i64, String)>,
    head: Option<u32>,
    heard: bool,
    begun: bool,
    /// The next frame to take, and the holes left before it.
    front: i64,
    holes: Vec<(i64, i64)>,
    /// What the disk was told the tracks reach to.
    reached: i64,
    silences: Silences,
    silence_said: bool,
    /// What there was no room to keep while the disk was busy.
    slow: Silences,
    slow_said: bool,
    pub gaps: u64,
    pub missing: u64,
    /// Of these, from before the stream began.
    not_there: u64,
    /// Samples that are NaN or infinite.
    pub not_numbers: u64,
    /// The first of them, not yet said.
    first_not_number: Option<i64>,
    samples: Vec<f32>,
    marks: Vec<FrameState>,
}

/// Now, as a track is asked to look and to take.
#[derive(Clone, Copy)]
pub(super) struct Now {
    /// On this computer's clock, and on the line's.
    pub here: i64,
    pub time: i64,
}

impl Track {
    pub fn new(
        index: usize,
        name: String,
        stream: &StreamInfo,
        one_file: bool,
        session: ReceiveSession,
    ) -> Track {
        let mut reader = session.reader();
        Track {
            name,
            rate: stream.sample_rate,
            channels: usize::from(stream.channels),
            float: stream.encoding == Encoding::F32,
            one_file,
            index,
            packet_frames: stream.frames_per_packet,
            restarts: reader.restarts_settled().0,
            reader,
            common: session.timing_now() == Timing::Ptp,
            session,
            offset: None,
            placing: true,
            arrival: Arrival::default(),
            ahead: 0,
            lead: None,
            restarted: None,
            note: None,
            head: None,
            heard: false,
            begun: false,
            front: 0,
            holes: Vec::new(),
            reached: 0,
            silences: Silences::default(),
            silence_said: false,
            slow: Silences::default(),
            slow_said: false,
            gaps: 0,
            missing: 0,
            not_there: 0,
            not_numbers: 0,
            first_not_number: None,
            samples: Vec::new(),
            marks: Vec::new(),
        }
    }

    /// Whether the line's own clock times it.
    pub fn common(&self) -> bool {
        self.common
    }

    /// Whether anything was ever received, and whether its place is known.
    pub fn heard(&self) -> bool {
        self.heard
    }

    pub fn placed(&self) -> bool {
        self.offset.is_some() && !self.placing
    }

    pub fn channels(&self) -> u16 {
        self.channels as u16
    }

    /// Whether all up to `end` is taken or given up.
    pub fn done(&self, end: i64) -> bool {
        let measuring = self.restarted.is_some() && self.arrival.so_far().is_some();
        self.front >= end && self.holes.is_empty() && !measuring
    }

    /// The recording begins: what is heard already belongs to it from its
    /// first frame.
    pub fn begin(&mut self, say: &mut Vec<String>) {
        self.begun = self.heard;
        if !self.heard {
            self.silence_said = true;
            say.push(format!(
                "\"{}\" is not heard yet: silence until it comes",
                self.name
            ));
        }
    }

    /// The position the stream itself is at now.
    pub fn position(&self, line: &Line, now: Now) -> i64 {
        line.position(self.rate, now.time) + self.ahead
    }

    /// Looks at what came and where it belongs. `moved`: the frames by which
    /// the line's clock was set.
    pub fn look(&mut self, line: &Line, now: Now, moved: i64, say: &mut Vec<String>) {
        if moved != 0 {
            self.arrival.forget();
            self.lead = None;
            if !self.common {
                // The line's clock was set, not the stream's.
                self.offset = self.offset.map(|o| o.wrapping_sub(moved as u32));
            }
        }
        let common = self.session.timing_now() == Timing::Ptp;
        if common != self.common {
            self.common = common;
            self.arrival.forget();
            self.lead = None;
            self.restarted = None;
            say.push(format!(
                "\"{}\" is {} from {} on",
                self.name,
                if common {
                    "timed by the common clock"
                } else {
                    "not timed by the common clock any more: its samples follow each other as \
                     they were sent,"
                },
                at_text(self.front.max(0) as u64, self.rate)
            ));
        }
        let head = self.reader.head();
        // Looked at some time after `now`, behind the other tracks: when is
        // asked last, so that no packet seems to have come too early.
        let since = local_now_ns() - now.here;
        let mut news = head.filter(|_| head != self.head);
        self.head = head;
        self.heard |= news.is_some();
        let (restarts, _) = self.reader.restarts_settled();
        if restarts != self.restarts {
            self.restarts = restarts;
            let so_far = self.arrival.so_far().zip(self.offset);
            self.lead = self
                .lead
                .or(so_far.map(|(by_arrival, offset)| apart(by_arrival, offset)));
            self.restarted.get_or_insert(self.front);
            self.arrival.forget();
            self.placing = !self.common;
            news = None; // It may be the old sender's still.
        }
        if self.common {
            self.offset = Some(self.session.media().offset);
            self.placing = false;
            self.ahead = 0;
        }
        let first = line.first(self.rate);
        let frame = first + line.position(self.rate, now.time + since);
        if let Some(head) = news {
            let packet = head.wrapping_sub(self.packet_frames);
            self.arrival.heard(packet, frame, now.here);
        }
        let Some(by_arrival) = self.arrival.offset(now.here) else {
            return;
        };
        self.arrival.forget();
        let ahead = self.offset.map(|offset| apart(by_arrival, offset));
        if self.common {
            let before = std::mem::replace(&mut self.lead, ahead);
            if let (Some(before), Some(ahead)) = (before, ahead) {
                self.note_jump(ahead - before, first);
            }
            self.restarted = None;
            return;
        }
        match ahead {
            Some(ahead)
                if !self.placing || (ahead - self.ahead).abs() <= frames_of(SAME_NS, self.rate) =>
            {
                self.note_jump(ahead - self.ahead, first);
                self.ahead = ahead;
            }
            _ => self.place(by_arrival, first),
        }
        self.restarted = None;
        self.placing = false;
    }

    /// Puts the stream where its packets' arrival says; not over what is
    /// written already, if it ran ahead of the line before.
    fn place(&mut self, by_arrival: u32, first: i64) {
        let mut offset = by_arrival;
        if let (true, Some(from)) = (self.begun, self.begins()) {
            let front = ((first + self.front) as u32).wrapping_add(by_arrival);
            let over = i64::from(front.wrapping_sub(from) as i32);
            if over > 0 && over <= self.ahead.max(0) + frames_of(EARLY_NS, self.rate) {
                offset = by_arrival.wrapping_sub(over as u32);
            }
        }
        self.offset = Some(offset);
        self.ahead = apart(by_arrival, offset);
        if self.restarted.is_some() && self.ahead > self.least_jump() {
            self.note(self.ahead, first, |far| {
                format!(
                    "its sender restarted: its audio goes on {far} later than its packets came, \
                     so that nothing recorded before is written over"
                )
            });
        }
    }

    /// The timestamp the stream begins with since its last restart. (After a
    /// jump the ring reaches back to frames that were never sent.)
    fn begins(&mut self) -> Option<u32> {
        let from = self.reader.stream_from()?;
        let held = apart(self.reader.head()?, from);
        let mut marks = vec![FrameState::NotYet; held.max(0) as usize];
        self.reader.marks(from, &mut marks);
        let first = marks.iter().position(|mark| *mark == FrameState::Audio)?;
        Some(from.wrapping_add(first as u32))
    }

    fn least_jump(&self) -> i64 {
        frames_of(JUMP_NS, self.rate).max(i64::from(self.packet_frames))
    }

    /// The sender restarted, and its timestamps are now `frames` further
    /// ahead of when its packets come than before. Its audio stays where they
    /// say: whether they or the packets' delay changed, nothing here can
    /// tell.
    fn note_jump(&mut self, frames: i64, first: i64) {
        if self.restarted.is_none() || frames.abs() <= self.least_jump() {
            return;
        }
        let way = if frames > 0 { "later" } else { "earlier" };
        self.note(frames, first, |far| {
            format!(
                "its sender restarted: against when its packets come, its timestamps are about {far} \
                 {way} than before. The audio is where they say, not moved"
            )
        });
    }

    /// Something to note where the restarted sender's audio begins.
    fn note(&mut self, frames: i64, first: i64, text: impl Fn(String) -> String) {
        let base = (first as u32).wrapping_add(self.offset.unwrap_or(0));
        let front = self.restarted.unwrap_or(self.front);
        // Not before what was recorded of the old one.
        let on = self
            .begins()
            .map_or(0, |from| apart(from, base.wrapping_add(front as u32)));
        let frames = frames.unsigned_abs();
        let far = format!("{} ({frames} samples)", long_text(frames, self.rate));
        self.note = Some((front + on.max(0), text(far)));
    }

    /// Hands over what came, up to `end`; `last` waits for nothing any more.
    pub fn take(
        &mut self,
        line: &Line,
        now: Now,
        end: i64,
        last: bool,
        disk: &Disk,
        say: &mut Vec<String>,
    ) {
        let position = self.position(line, now);
        let may_read = !self.placing && (!self.common || self.session.anchor().read().playing);
        let base = match self.offset {
            Some(offset) if may_read => Some((line.first(self.rate) as u32).wrapping_add(offset)),
            _ => None,
        };
        let wait = if base.is_some() { WAIT_NS } else { HELD_NS };
        let given_up = match last {
            true => end,
            false => (position - frames_of(wait, self.rate)).min(end),
        };
        self.fill_holes(base, given_up, disk);
        let written = match base {
            Some(base) => {
                let until = (position + frames_of(EARLY_NS, self.rate)).min(end);
                self.go_on(base, until, disk)
            }
            None => false,
        };
        if self.front < given_up {
            let why = match (self.begun, base) {
                (false, _) => Why::NotYetThere,
                (true, None) => Why::Held,
                (true, Some(_)) => Why::Missing,
            };
            self.silent(self.front, given_up, why, disk);
            self.front = given_up;
        }
        if self.silences.open().is_some_and(|gap| {
            let over = gap.at + gap.frames;
            // One that reaches the end is over too: nothing looks again once all is taken.
            (over < self.front || over >= end) && !self.holes.iter().any(|hole| hole.0 == over)
        }) || last
        {
            let gap = self.silences.close();
            self.over(gap, disk);
        }
        if let Some((at, text)) = self.note.take().filter(|(at, _)| (0..end).contains(at)) {
            disk.give(Message::Mark {
                stream: self.index,
                at: at as u64,
                text,
            });
        }
        if let Some(at) = self.first_not_number.take() {
            say.push(format!(
                "\"{}\" sends samples that are not numbers (NaN or infinity), the first at {} \
                 (sample {at}). They are kept as they came; a player may fall silent, make a loud \
                 noise or refuse the file",
                self.name,
                at_text(at as u64, self.rate)
            ));
        }
        self.tell_silence(say);
        self.tell_slow(last, end, disk, say);
        let far = self.front - self.reached >= i64::from(self.rate) / 2;
        if !written && (far || last) && self.front > self.reached {
            self.reached = self.front;
            disk.give(Message::Upto {
                stream: self.index,
                frames: self.front as u64,
            });
        }
    }

    /// Reads `frames` at `at`: false if the stream changed under the read.
    fn read(&mut self, base: u32, at: i64, frames: usize) -> bool {
        self.samples.resize(frames * self.channels, 0.0);
        self.marks.resize(frames, FrameState::NotYet);
        self.reader.read_marked(
            base.wrapping_add(at as u32),
            &mut self.samples,
            &mut self.marks,
        );
        self.reader.restarts_settled().0 == self.restarts
    }

    /// The runs of audio, and of none, in what was last read.
    fn runs(&self) -> Vec<(usize, usize, bool)> {
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        for (n, mark) in self.marks.iter().enumerate() {
            let audio = *mark == FrameState::Audio;
            match runs.last_mut() {
                Some(run) if run.2 == audio => run.1 = n + 1,
                _ => runs.push((n, n + 1, audio)),
            }
        }
        runs
    }

    /// Puts what came late into its holes, and gives up those that end
    /// before `given_up`.
    fn fill_holes(&mut self, base: Option<u32>, given_up: i64, disk: &Disk) {
        for (from, to) in std::mem::take(&mut self.holes) {
            let mut left = vec![(from, to)];
            if let Some(base) = base {
                if self.read(base, from, (to - from) as usize) {
                    left.clear();
                    for (a, b, audio) in self.runs() {
                        if audio {
                            self.give(from, a, b, disk);
                        } else {
                            left.push((from + a as i64, from + b as i64));
                        }
                    }
                }
            }
            for (a, b) in left {
                if b <= given_up {
                    self.silent(a, b, Why::Missing, disk);
                } else {
                    self.holes.push((a, b));
                }
            }
        }
    }

    /// Takes what came from the front on. Whether there was any.
    fn go_on(&mut self, base: u32, until: i64, disk: &Disk) -> bool {
        let block = i64::from(self.rate / 10).max(1);
        let mut any = false;
        while self.front < until {
            let frames = block.min(until - self.front);
            if !self.read(base, self.front, frames as usize) {
                break;
            }
            let runs = self.runs();
            let end = match runs.iter().rfind(|run| run.2) {
                Some(run) => run.1 as i64,
                None => {
                    // Nothing in it: a hole if there is something behind it.
                    let ahead = self.head.map_or(0, |head| {
                        let front = base.wrapping_add(self.front as u32);
                        i64::from(head.wrapping_sub(front) as i32)
                    });
                    if ahead <= frames || self.front + ahead > until + block {
                        break;
                    }
                    frames
                }
            };
            for (a, b, audio) in runs {
                let (from, to) = (self.front + a as i64, self.front + b as i64);
                if audio {
                    self.begun = true;
                    any = true;
                    self.give(self.front, a, b, disk);
                } else if (b as i64) <= end {
                    if self.begun {
                        self.holes.push((from, to));
                    } else {
                        // No packet sent before the first one will come.
                        self.silent(from, to, Why::NotYetThere, disk);
                    }
                }
            }
            self.front += end;
        }
        any
    }

    /// Hands over the frames `a` to `b` of what was read at `at`.
    fn give(&mut self, at: i64, a: usize, b: usize, disk: &Disk) {
        let channels = self.channels;
        let read = &self.samples[a * channels..b * channels];
        let float = self.float;
        let mut samples = Vec::with_capacity(read.len() * 4);
        if self.one_file {
            read.iter()
                .for_each(|sample| wav::put(*sample, float, &mut samples));
        } else {
            for channel in 0..channels {
                for sample in read.iter().skip(channel).step_by(channels) {
                    wav::put(*sample, float, &mut samples);
                }
            }
        }
        let not_number = read.iter().position(|sample| !sample.is_finite());
        let not_numbers = read.iter().filter(|sample| !sample.is_finite()).count();
        let at = at + a as i64;
        let frames = (b - a) as i64;
        let given = disk.give(Message::Audio {
            stream: self.index,
            at: at as u64,
            frames: frames as u64,
            samples,
        });
        if given {
            self.reached = self.reached.max(at + frames);
            if let (0, Some(n)) = (self.not_numbers, not_number) {
                self.first_not_number = Some(at + (n / channels) as i64);
            }
            self.not_numbers += not_numbers as u64;
        } else {
            let gap = self.slow.silent(Gap {
                at,
                frames,
                why: Why::SlowDisk,
            });
            self.over(gap, disk);
        }
    }

    fn silent(&mut self, from: i64, to: i64, why: Why, disk: &Disk) {
        let gap = self.silences.silent(Gap {
            at: from,
            frames: to - from,
            why,
        });
        self.over(gap, disk);
    }

    /// A gap is over: counted, and listed.
    fn over(&mut self, gap: Option<Gap>, disk: &Disk) {
        if let Some(gap) = gap {
            self.gaps += 1;
            self.missing += gap.frames as u64;
            if gap.why == Why::NotYetThere {
                self.not_there += gap.frames as u64;
            }
            disk.give(Message::Gap {
                stream: self.index,
                gap,
            });
        }
    }

    /// Says a silence of a second or more while it lasts, and its end.
    fn tell_silence(&mut self, say: &mut Vec<String>) {
        let long = self
            .silences
            .open()
            .filter(|gap| gap.frames >= i64::from(self.rate));
        match long {
            Some(gap) if !self.silence_said => {
                self.silence_said = true;
                say.push(format!(
                    "\"{}\" is silence from {} on: {}",
                    self.name,
                    at_text(gap.at as u64, self.rate),
                    gap.why.text()
                ));
            }
            None if self.silence_said && self.begun => {
                self.silence_said = false;
                let first = self.missing == self.not_there;
                say.push(match first {
                    true => format!("\"{}\" has begun", self.name),
                    false => format!("\"{}\" is recorded again", self.name),
                });
            }
            _ => {}
        }
    }

    fn tell_slow(&mut self, last: bool, end: i64, disk: &Disk, say: &mut Vec<String>) {
        let Some(gap) = self.slow.open().copied() else {
            return;
        };
        if !self.slow_said {
            self.slow_said = true;
            say.push(format!(
                "The disk is too slow: \"{}\" has silence from {} on until it has caught up",
                self.name,
                at_text(gap.at as u64, self.rate)
            ));
        }
        let over = gap.at + gap.frames;
        if last || over < self.front || over >= end {
            self.slow_said = false;
            say.push(format!(
                "The disk has caught up: \"{}\" lacks {}",
                self.name,
                long_text(gap.frames as u64, self.rate)
            ));
            let gap = self.slow.close();
            self.over(gap, disk);
        }
    }
}
