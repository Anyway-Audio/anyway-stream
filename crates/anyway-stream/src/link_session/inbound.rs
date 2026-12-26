// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The receiving half of a link, with no I/O: packets and the time in,
//! audio in a ring and a clock to play it by out.
//!
//! The clock given to the player is the stream's own (or, on common time,
//! PTP's) less the link's delay. So a player needs to know nothing of the
//! delay, and a change of it reaches every player the same way.

use std::sync::Arc;

use anyway_link_core::delay::{self, Change, Choice, Held, Spread};
use anyway_link_core::repair::{Came, Counts, Pace, Repair};
use anyway_link_core::status::Health;
use anyway_link_core::timeline::{Place, Timeline};
use anyway_link_core::wire::{Format, Pcm};
use anyway_link_core::{MS, SECOND};
use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::rtp::RtpPacket;

use crate::clock::{ClockModel, MediaClock};
use crate::receiver::{Receiver, ReceiverConfig};
use crate::ring::RingReader;
use crate::stream_clock::{Heard, SharedStreamClock, StreamClock};

/// A step of the path from this on is told apart from drift.
const PATH_STEP_NS: i64 = 5 * MS;
/// Taken for the round trip until it is measured.
const UNKNOWN_ROUND_TRIP_NS: i64 = 100 * MS;
/// A missing packet is asked for this often. A burst of loss on the way back
/// then costs milliseconds, not round trips; the other end sends no more
/// copies for it.
const ASK_EVERY_NS: i64 = 10 * MS;
/// A player that reads further behind than this has stopped.
const PLAYER_BEHIND_NS: i64 = SECOND;
/// How long a loss or a dropout shows in the health.
const SHOWN_FOR_NS: i64 = 10 * SECOND;
/// The far end's traceable time and ours must agree to this: packets that
/// seem to come from the future by more say that one of them is wrong.
const COMMON_TIME_WITHIN_NS: i64 = MS;
/// On common time, a far clock that runs this far from ours for this long
/// is not what it says it is.
const COMMON_TIME_PPM: f64 = 10.0;
const COMMON_TIME_OFF_NS: i64 = 60 * SECOND;

/// This end's own PTP time, if it has one.
#[derive(Debug, Clone, Copy)]
pub(super) struct OurTime {
    pub model: ClockModel,
    pub traceable: bool,
}

/// What [`Inbound::tick`] is told.
#[derive(Debug, Clone, Copy)]
pub(super) struct Around {
    /// The round trip and how much it varies.
    pub round_trip: Option<(i64, i64)>,
    pub ours: Option<OurTime>,
    /// The far end says its time is traceable.
    pub far_traceable: bool,
    /// The far end is there and is sending: silence is a dropout.
    pub far_sending: bool,
}

pub(super) fn encoding(pcm: Pcm) -> Encoding {
    match pcm {
        Pcm::L16 => Encoding::L16,
        // The only other one [`Format`] can hold.
        _ => Encoding::L24,
    }
}

/// See the module's text.
pub(super) struct Inbound {
    format: Format,
    choice: Choice,
    ceiling_ns: i64,
    measure_ns: i64,
    media: MediaClock,
    timeline: Timeline,
    began: bool,
    repair: Repair,
    receiver: Receiver,
    clock: StreamClock,
    played: Arc<SharedStreamClock>,
    spread: Spread,
    measuring_since: Option<i64>,
    /// The newest packet's transit against its number, and its timestamp
    /// and arrival: to place the measured floor on a clock's line.
    newest: Option<(i64, u32, i64)>,
    held: Option<Held>,
    common: bool,
    /// Since when the far end's clock ran away from ours on common time.
    off_since: Option<i64>,
    /// Common time was left because the far end's clock ran away: not used
    /// again on this link.
    distrusted: bool,
    /// The model the delay is taken off, as last told.
    line: Option<ClockModel>,
    published: Option<ClockModel>,
    arrived: u32,
    refused: u64,
    restarts: u32,
    lost_seen: (u64, i64),
    dropouts_seen: (u64, i64),
    beyond: bool,
    /// The latest a packet came behind the line, lately.
    latest: Worst,
}

/// The largest of what was noted in this second and the one before.
#[derive(Debug, Clone, Copy)]
pub(super) struct Worst {
    now: i64,
    before: i64,
    since_ns: i64,
}

impl Worst {
    pub fn new() -> Worst {
        Worst {
            now: i64::MIN,
            before: i64::MIN,
            since_ns: 0,
        }
    }

    pub fn note(&mut self, now_ns: i64, value: i64) {
        if now_ns - self.since_ns >= SECOND {
            // Older than both: gone.
            let last = now_ns - self.since_ns < 2 * SECOND;
            self.before = if last { self.now } else { i64::MIN };
            self.now = i64::MIN;
            self.since_ns = now_ns;
        }
        self.now = self.now.max(value);
    }

    /// `None` when nothing was noted in the last two seconds.
    pub fn read(&self, now_ns: i64) -> Option<i64> {
        let worst = self.now.max(self.before);
        (worst != i64::MIN && now_ns - self.since_ns < 2 * SECOND).then_some(worst)
    }
}

impl Inbound {
    pub fn new(format: Format, choice: Choice, ceiling_ns: i64, measure_ns: i64) -> Inbound {
        let rate = format.sample_rate;
        // Twice the ceiling, as for any receiver: the delay, and room for a
        // player's own.
        let frames = (2 * ceiling_ns as i128 * rate as i128 / SECOND as i128) as usize;
        let config = ReceiverConfig::new(
            format.payload_type,
            encoding(format.pcm),
            format.channels as usize,
            rate,
            frames,
        );
        Inbound {
            format,
            choice,
            ceiling_ns,
            measure_ns,
            media: MediaClock {
                sample_rate: rate,
                offset: 0,
            },
            timeline: Timeline::new(format.frames),
            began: false,
            repair: Repair::new(
                (2 * ceiling_ns / format.packet_ns()) as usize,
                format.packet_ns(),
            ),
            receiver: Receiver::new(config),
            clock: StreamClock::new(rate, true).with_path_steps(PATH_STEP_NS, ceiling_ns),
            played: Arc::new(SharedStreamClock::new()),
            spread: Spread::new(),
            measuring_since: None,
            newest: None,
            held: None,
            common: false,
            off_since: None,
            distrusted: false,
            line: None,
            published: None,
            arrived: 0,
            refused: 0,
            restarts: 0,
            lost_seen: (0, i64::MIN),
            dropouts_seen: (0, i64::MIN),
            beyond: false,
            latest: Worst::new(),
        }
    }

    pub fn format(&self) -> &Format {
        &self.format
    }

    pub fn reader(&self) -> RingReader {
        self.receiver.reader()
    }

    pub fn played(&self) -> Arc<SharedStreamClock> {
        self.played.clone()
    }

    pub fn arrived(&self) -> u32 {
        self.arrived
    }

    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// How often the far end's stream began again.
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// For RTCP: the newest sequence number, with the wraps above it
    /// counted from where the stream began, and the arrival jitter in
    /// timestamp units.
    pub fn highest_sequence(&self) -> u32 {
        let newest = self.repair.newest().unwrap_or(0);
        let sequence = self.timeline.sequence(newest).unwrap_or(0);
        ((newest >> 16) as u32) << 16 | sequence as u32
    }

    pub fn jitter(&self) -> u32 {
        (self.receiver.counts().jitter_ns * self.format.sample_rate as f64 / 1e9) as u32
    }

    pub fn counts(&self) -> Counts {
        self.repair.counts()
    }

    pub fn delay_ns(&self, now_ns: i64) -> Option<i64> {
        self.held.as_ref().map(|held| held.at(now_ns))
    }

    /// How much of the delay the latest packet of the last second or two left
    /// over: below zero, it came too late.
    pub fn margin_ns(&self, now_ns: i64) -> Option<i64> {
        Some(self.delay_ns(now_ns)? - self.latest.read(now_ns)?)
    }

    /// The delay it is growing to, while it is.
    pub fn growing_to(&self, now_ns: i64) -> Option<i64> {
        let held = self.held.as_ref()?;
        held.is_growing(now_ns).then(|| held.target())
    }

    /// The far end's clock was said to be traceable, and is not.
    pub fn is_distrusted(&self) -> bool {
        self.distrusted
    }

    pub fn on_common_time(&self) -> bool {
        self.common
    }

    /// Audio comes later than the delay can cover.
    pub fn is_beyond(&self) -> bool {
        self.beyond
    }

    /// How much faster the far end's clock runs than this machine's, in
    /// parts per million.
    pub fn far_ppm(&self) -> Option<f64> {
        let model = self.clock.model()?;
        self.clock.settled().then_some(model.drift * 1e6)
    }

    pub fn health(&self, now_ns: i64) -> Health {
        let lately = |at: i64| at != i64::MIN && now_ns - at < SHOWN_FOR_NS;
        if lately(self.dropouts_seen.1) {
            Health::Dropouts
        } else if lately(self.lost_seen.1) {
            Health::Repairing
        } else {
            Health::Good
        }
    }

    /// Its memory for audio and repair, in bytes.
    #[cfg(test)]
    pub fn memory(&self) -> (usize, usize) {
        let ring = self.receiver.capacity_frames() * self.format.channels as usize * 4;
        (ring, self.repair.memory())
    }

    /// The far end sends the same audio from a new source from now on: a
    /// new stream, on a line whose delay is known already.
    pub fn new_source(&mut self, ssrc: u32) {
        if self.format.ssrc != ssrc {
            self.format.ssrc = ssrc;
            self.timeline.reset();
        }
    }

    /// The far end stopped sending because the line was full.
    pub fn line_was_full(&mut self, now_ns: i64) {
        if let Some(held) = &mut self.held {
            held.line_was_full(now_ns);
        }
        self.beyond = false;
    }

    /// How far behind the line in use a packet came.
    fn lateness_ns(&self, arrival_ns: i64, timestamp: u32) -> Option<i64> {
        let line = self.line?;
        Some(self.behind(&line, arrival_ns, timestamp))
    }

    fn behind(&self, line: &ClockModel, arrival_ns: i64, timestamp: u32) -> i64 {
        let now = self.media.timestamp_at(line.ptp_ns(arrival_ns));
        let frames = now.wrapping_sub(timestamp) as i32 as i64;
        frames * SECOND / self.format.sample_rate as i64
    }

    /// Takes a packet of audio from the far end's present address.
    pub fn packet(
        &mut self,
        datagram: &[u8],
        arrival_ns: i64,
        round_trip: Option<(i64, i64)>,
    ) -> Option<Change> {
        let Ok(packet) = RtpPacket::parse(datagram) else {
            self.refused += 1;
            return None;
        };
        let header = packet.header;
        if header.ssrc != self.format.ssrc
            || header.payload_type != self.format.payload_type
            || packet.payload.len() != self.format.audio_bytes()
        {
            self.refused += 1;
            return None;
        }
        let round_trip_ns = round_trip.map_or(UNKNOWN_ROUND_TRIP_NS, |(trip, _)| trip);
        self.arrived = self.arrived.wrapping_add(1);
        let number = match self.timeline.place(header.sequence, header.timestamp) {
            Place::At(number) => number,
            Place::Begins => {
                self.repair.reset();
                if self.began {
                    self.restarts += 1;
                    self.clock.reset();
                    self.receiver.reset();
                    if self.held.is_none() {
                        self.measuring_since = None;
                    }
                }
                self.began = true;
                0
            }
        };
        // Not the round trip assumed: a copy that is here before that would
        // be taken for a packet out of order, and packets lost later asked
        // for late, for ten to twenty seconds. While it is unknown, whatever
        // comes after it was asked for is a copy.
        let copy_after_ns = round_trip.map_or(0, |(trip, _)| trip);
        let came = self.repair.came(number, arrival_ns, copy_after_ns);
        if matches!(came, Came::Duplicate | Came::TooOld) {
            return None;
        }
        // Its headers were read above, and the format was agreed.
        let _ = self.receiver.push(datagram, arrival_ns, None);
        if came == Came::New {
            self.clock
                .packet_heard(arrival_ns, header.timestamp, Heard::default());
            if !self.common {
                self.line = self.clock.model();
            }
        }
        // A copy says nothing of how packets come by themselves.
        if came == Came::Repair {
            return None;
        }
        let transit = arrival_ns - number * self.format.packet_ns();
        if self.held.is_none() {
            if self.measuring_since.is_none() {
                self.measuring_since = Some(arrival_ns);
                self.spread.reset();
            }
            self.spread.note(transit);
        }
        if came == Came::New {
            self.newest = Some((transit, header.timestamp, arrival_ns));
        }
        let lateness = self.lateness_ns(arrival_ns, header.timestamp)?;
        self.latest.note(arrival_ns, lateness);
        let change = self
            .held
            .as_mut()?
            .packet(arrival_ns, lateness, round_trip_ns);
        match change {
            Some(Change::BeyondCeiling) => self.beyond = true,
            Some(_) => self.beyond = false,
            None => {}
        }
        change
    }

    /// Ends the measuring when it is due: chooses the clock and the delay.
    fn settle(&mut self, now_ns: i64, around: &Around) {
        if self.held.is_some() {
            return;
        }
        let Some(since) = self.measuring_since else {
            return;
        };
        let measured = now_ns - since >= self.measure_ns && self.spread.packets() >= 100;
        let (cover, round_trip) = match (self.choice, around.round_trip) {
            (Choice::Fixed(_), _) => (0, 0),
            (Choice::Preset(preset), Some((trip, varies))) if measured => {
                (preset.cover_ns(), trip + varies)
            }
            _ => return,
        };
        let Some((transit, timestamp, arrival)) = self.newest else {
            return;
        };
        let Some((floor, spread)) = self.spread.figures() else {
            return;
        };
        // The path's own floor, against true time, if both ends have it.
        let common = around
            .ours
            .filter(|ours| ours.traceable && around.far_traceable)
            .map(|ours| (ours.model, self.behind(&ours.model, arrival, timestamp)))
            .map(|(model, behind)| (model, behind - (transit - floor)))
            .filter(|(_, floor)| (-COMMON_TIME_WITHIN_NS..self.ceiling_ns).contains(floor));
        let from_line = match common {
            Some((model, floor)) => {
                self.common = true;
                self.line = Some(model);
                floor + spread
            }
            None => spread,
        };
        let delay = match self.choice {
            Choice::Fixed(delay) => delay,
            _ => delay::choose(from_line, round_trip, cover, self.ceiling_ns),
        };
        let held = Held::new(self.choice, delay, self.ceiling_ns, !self.common, now_ns);
        self.held = Some(held);
    }

    /// Keeps to common time while both ends have it; otherwise goes on by
    /// the stream's own clock, from the same place in the audio.
    fn check_common(&mut self, now_ns: i64, around: &Around) {
        if !self.common {
            return;
        }
        if let Some(ours) = around
            .ours
            .filter(|ours| ours.traceable && around.far_traceable)
        {
            self.line = Some(ours.model);
            let away = self.clock.settled()
                && self.clock.model().is_some_and(|own| {
                    ((own.drift - ours.model.drift) * 1e6).abs() > COMMON_TIME_PPM
                });
            if !away {
                self.off_since = None;
                return;
            }
            if now_ns - *self.off_since.get_or_insert(now_ns) < COMMON_TIME_OFF_NS {
                return;
            }
            self.distrusted = true;
        }
        let (Some(line), Some(own)) = (self.line, self.clock.model()) else {
            return;
        };
        // The two lines' distance, by the timestamps they give now.
        let frames = self
            .media
            .timestamp_at(own.ptp_ns(now_ns))
            .wrapping_sub(self.media.timestamp_at(line.ptp_ns(now_ns))) as i32;
        let ahead = frames as i64 * SECOND / self.format.sample_rate as i64;
        if let Some(held) = &mut self.held {
            held.shift(ahead, true);
        }
        self.common = false;
        self.line = Some(own);
    }

    fn publish(&mut self, now_ns: i64) {
        let model = match (self.line, &self.held) {
            (Some(line), Some(held)) => Some(ClockModel {
                ptp_ref: line.ptp_ref - held.at(now_ns),
                ..line
            }),
            _ => None,
        };
        if model != self.published {
            self.published = model;
            self.played.publish(model);
        }
    }

    /// The packets up to this one have been played: what is missing of them
    /// was heard. By what a player says it read, which may be a little after
    /// a frame was due (a recorder reads now and then); with no player, or
    /// one that stopped, by the clock (`playing`).
    fn heard(&self, playing: Option<(i64, u32)>) -> Option<i64> {
        let (due, _) = playing?;
        let read = self
            .receiver
            .played()
            .and_then(|end| self.timeline.holding(end))
            // One whose first frames were read counts as read.
            .map(|(number, into)| number + (into > 0) as i64);
        let behind = PLAYER_BEHIND_NS / self.format.packet_ns();
        match read {
            Some(read) if (due - behind..=due + 1).contains(&read) => Some(read),
            _ => Some(due),
        }
    }

    /// Does what is due now, and gives the packets to ask for, by their
    /// sequence numbers, into `wanted`: how many.
    pub fn tick(&mut self, now_ns: i64, around: &Around, wanted: &mut [u16]) -> usize {
        self.settle(now_ns, around);
        self.check_common(now_ns, around);
        self.publish(now_ns);

        let playing = self
            .published
            .map(|model| self.media.timestamp_at(model.ptp_ns(now_ns)))
            .and_then(|timestamp| self.timeline.holding(timestamp));
        let expected = self.heard(playing).filter(|_| around.far_sending);
        self.repair.play(now_ns, expected);
        let counts = self.repair.counts();
        if counts.lost != self.lost_seen.0 {
            self.lost_seen = (counts.lost, now_ns);
        }
        if counts.dropouts != self.dropouts_seen.0 {
            self.dropouts_seen = (counts.dropouts, now_ns);
        }
        if !around.far_sending || !self.repair.is_missing_any() {
            return 0;
        }

        let trip = around
            .round_trip
            .map_or(UNKNOWN_ROUND_TRIP_NS, |(trip, _)| trip);
        let delay = self.delay_ns(now_ns).unwrap_or(2 * UNKNOWN_ROUND_TRIP_NS);
        let pace = Pace::new(trip, ASK_EVERY_NS, delay - 2 * trip - 20 * MS);
        let (frames, rate) = (self.format.frames as i64, self.format.sample_rate as i64);
        let due = |number: i64| {
            let (at, into) = playing?;
            Some(now_ns + ((number - at) * frames - into as i64) * SECOND / rate)
        };
        let mut numbers = [0i64; 256];
        let most = numbers.len().min(wanted.len());
        let count = self.repair.ask(now_ns, &pace, due, &mut numbers[..most]);
        let mut written = 0;
        for number in &numbers[..count] {
            if let Some(sequence) = self.timeline.sequence(*number) {
                wanted[written] = sequence;
                written += 1;
            }
        }
        written
    }
}
