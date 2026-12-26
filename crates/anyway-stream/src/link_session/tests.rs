// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The receiving half against a made-up path, in made-up time: the same on
//! every system, and an hour of it in seconds. Every frame carries its own
//! timestamp, so what is played is compared with what was sent.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use anyway_link_core::delay::{Choice, Preset, CEILING_NS, MEASURE_NS};
use anyway_link_core::history::History;
use anyway_link_core::wire::{Format, Pcm};
use anyway_link_core::{MS, SECOND};
use anyway_stream_proto::rtp::{RtpHeader, HEADER_LEN};

use super::inbound::{Around, Inbound, OurTime};
use super::outbound::Outbound;
use crate::clock::{ClockModel, ClockSource, MediaClock};
use crate::delivery::FrameState;
use crate::ring::RingReader;

const FRAMES: u32 = 48;

fn stereo() -> Format {
    Format::new(Pcm::L24, 2, 48_000, FRAMES as u16, 97, 77)
}

struct Random(u64);

impl Random {
    /// 0.0 to 1.0.
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// One way of a path.
struct Way {
    /// Loss in bursts: the share lost, and the mean length of a burst.
    loss: f64,
    burst: f64,
    losing: bool,
    /// Every `outage.0` ns, everything is lost for `outage.1`.
    outage: (i64, i64),
    delay: i64,
    /// Packets come up to this much later, in order unless `disorder`.
    jitter: i64,
    /// The share of packets that take the whole jitter and may be passed.
    disorder: f64,
    last: i64,
}

impl Way {
    fn new(delay: i64) -> Way {
        Way {
            loss: 0.0,
            burst: 1.0,
            losing: false,
            outage: (i64::MAX, 0),
            delay,
            jitter: 0,
            disorder: 0.0,
            last: i64::MIN,
        }
    }

    fn arrival(&mut self, now: i64, random: &mut Random) -> Option<i64> {
        let roll = random.next();
        if self.losing {
            self.losing = roll >= 1.0 / self.burst;
        } else {
            self.losing = roll < self.loss / (1.0 - self.loss) / self.burst;
        }
        let out = now % self.outage.0 < self.outage.1 && now >= self.outage.0;
        let late = (random.next() * self.jitter as f64) as i64;
        let strays = random.next() < self.disorder;
        if self.losing || out {
            return None;
        }
        if strays {
            return Some(now + self.delay + self.jitter);
        }
        if self.disorder > 0.0 {
            return Some(now + self.delay + late / 10);
        }
        self.last = self.last.max(now + self.delay + late);
        Some(self.last)
    }
}

struct Lab {
    now: i64,
    random: Random,
    there: Way,
    back: Way,
    /// How fast the sender's clock runs, in ppm; and its frames so far.
    ppm: Box<dyn Fn(i64) -> f64>,
    sent_ns: f64,
    next: u32,
    first: u32,
    history: History,
    inbound: Inbound,
    reader: RingReader,
    clock: std::sync::Arc<dyn ClockSource>,
    air: BinaryHeap<Reverse<(i64, u64, Vec<u8>)>>,
    asks: BinaryHeap<Reverse<(i64, u16)>>,
    count: u64,
    copies: u64,
    ours: Option<OurTime>,
    far_traceable: bool,
    /// The next frame a player plays, and what it heard.
    playing: Option<u32>,
    heard: u64,
    silent: u64,
    gaps: u64,
    in_gap: bool,
    /// How late the player reads, in ms: a sound card reads when a frame is
    /// due, a recorder a little after. And whether it says what it read.
    reads_late: i64,
    tells: bool,
    /// Times the player had to move its place in the audio.
    jumps: Vec<(i64, i32)>,
}

impl Lab {
    fn new(there: Way, back: Way, choice: Choice) -> Lab {
        let format = stereo();
        let inbound = Inbound::new(format, choice, CEILING_NS, MEASURE_NS);
        Lab {
            now: 100 * SECOND,
            random: Random(9),
            there,
            back,
            ppm: Box::new(|_| 0.0),
            sent_ns: 0.0,
            next: 0,
            first: 4_294_000_000 / FRAMES * FRAMES,
            history: History::new(HEADER_LEN + format.audio_bytes(), 2000),
            reader: inbound.reader(),
            clock: inbound.played(),
            inbound,
            air: BinaryHeap::new(),
            asks: BinaryHeap::new(),
            count: 0,
            copies: 0,
            ours: None,
            far_traceable: false,
            playing: None,
            heard: 0,
            silent: 0,
            gaps: 0,
            in_gap: false,
            reads_late: 0,
            tells: true,
            jumps: Vec::new(),
        }
    }

    fn preset(there: Way, back: Way, preset: Preset) -> Lab {
        Lab::new(there, back, Choice::Preset(preset))
    }

    fn packet(&self, n: u32) -> Vec<u8> {
        let mut bytes = vec![0; HEADER_LEN + stereo().audio_bytes()];
        let timestamp = self.first.wrapping_add(n * FRAMES);
        RtpHeader {
            marker: false,
            payload_type: 97,
            sequence: n as u16,
            timestamp,
            ssrc: 77,
        }
        .write(&mut bytes);
        for frame in 0..FRAMES {
            let value = mark(timestamp.wrapping_add(frame));
            for channel in 0..2 {
                let at = HEADER_LEN + (frame as usize * 2 + channel) * 3;
                bytes[at..at + 3].copy_from_slice(&value.to_be_bytes()[1..]);
            }
        }
        bytes
    }

    fn put(&mut self, bytes: Vec<u8>, at: i64) {
        if let Some(arrival) = self.there.arrival(at, &mut self.random) {
            self.count += 1;
            self.air.push(Reverse((arrival, self.count, bytes)));
        }
    }

    fn round_trip(&self) -> (i64, i64) {
        // In order, each packet waits for the latest before it.
        let way = |way: &Way| match way.disorder > 0.0 {
            true => way.delay,
            false => way.delay + way.jitter * 9 / 10,
        };
        (way(&self.there) + way(&self.back), self.there.jitter / 4)
    }

    /// Runs this many milliseconds.
    fn run(&mut self, ms: i64) {
        for _ in 0..ms {
            self.now += MS;
            self.sent_ns += MS as f64 * (1.0 + (self.ppm)(self.now) * 1e-6);
            while self.next as f64 * 1e6 <= self.sent_ns {
                let ago = (self.sent_ns - self.next as f64 * 1e6) as i64;
                let bytes = self.packet(self.next);
                self.history.keep(self.next as u16, &bytes);
                self.next += 1;
                self.put(bytes, self.now - ago);
            }
            while let Some(Reverse((due, sequence))) = self.asks.peek().copied() {
                if due > self.now {
                    break;
                }
                self.asks.pop();
                self.history.request(self.now, sequence);
            }
            let mut copy = vec![0; HEADER_LEN + stereo().audio_bytes()];
            for _ in 0..4 {
                if self
                    .history
                    .next_copy(self.now, self.round_trip().0, &mut copy)
                    .is_none()
                {
                    break;
                }
                self.copies += 1;
                self.put(copy.clone(), self.now);
            }
            let trip = Some(self.round_trip());
            while self.air.peek().is_some_and(|next| next.0 .0 <= self.now) {
                let Reverse((arrival, _, bytes)) = self.air.pop().unwrap();
                self.inbound.packet(&bytes, arrival, trip);
            }
            let around = Around {
                round_trip: trip,
                ours: self.ours,
                far_traceable: self.far_traceable,
                far_sending: true,
            };
            let mut wanted = [0; 256];
            let count = self.inbound.tick(self.now, &around, &mut wanted);
            // One datagram, there or lost as one.
            if count > 0 {
                if let Some(arrival) = self.back.arrival(self.now, &mut self.random) {
                    for sequence in &wanted[..count] {
                        self.asks.push(Reverse((arrival, *sequence)));
                    }
                }
            }
            self.play();
        }
    }

    /// Plays a millisecond as a sound card would, and compares it.
    fn play(&mut self) {
        let Some(model) = self.clock.clock() else {
            return;
        };
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 0,
        };
        // What was due in the millisecond before.
        let target = media
            .timestamp_at(model.ptp_ns(self.now - self.reads_late * MS))
            .wrapping_sub(FRAMES);
        let from = *self.playing.get_or_insert(target);
        let off = target.wrapping_sub(from) as i32;
        // A frame or two are drift, which a player's resampler takes up.
        let from = if off.abs() <= 48 {
            from
        } else {
            self.jumps.push((self.now, off));
            target
        };
        let frames = (FRAMES as i32 + off.clamp(-1, 1)) as u32;
        let mut samples = vec![0f32; frames as usize * 2];
        let mut marks = vec![FrameState::Audio; frames as usize];
        if self.tells {
            self.reader.mark_played(from.wrapping_add(frames));
        }
        self.reader.read_marked(from, &mut samples, &mut marks);
        for (index, frame) in samples.chunks(2).enumerate() {
            let here = marks[index] == FrameState::Audio;
            if here {
                let value = (frame[1] as f64 * 8_388_608.0).round() as i32;
                assert_eq!(
                    value & 0xff_ffff,
                    mark(from.wrapping_add(index as u32)) as i32,
                    "wrong audio at {} ms",
                    self.now / MS
                );
            }
            self.heard += here as u64;
            self.silent += !here as u64;
            self.gaps += (!here && !self.in_gap) as u64;
            self.in_gap = !here;
        }
        self.playing = Some(from.wrapping_add(frames));
    }

    /// How far behind the sender it plays, in milliseconds.
    fn behind_ms(&self) -> f64 {
        let sent = self.first as f64 + self.sent_ns * 48e-6;
        let playing = self.playing.unwrap().wrapping_sub(self.first) as f64 + self.first as f64;
        (sent - playing) / 48.0
    }
}

/// A frame's own value, never zero.
fn mark(timestamp: u32) -> u32 {
    (timestamp & 0x7f_ffff) | 1
}

/// Minutes each case runs: an hour when asked for by its own test.
fn minutes() -> i64 {
    match std::env::var("ANYWAY_LINK_LAB_MINUTES") {
        Ok(minutes) => minutes.parse().expect("minutes"),
        Err(_) => 3,
    }
}

#[test]
fn bursts_of_five_on_a_home_line_make_no_dropout() {
    let lossy = || Way {
        loss: 0.005,
        burst: 5.0,
        jitter: 10 * MS,
        ..Way::new(20 * MS)
    };
    let mut lab = Lab::preset(lossy(), lossy(), Preset::Normal);
    lab.run(minutes() * 60_000);
    let counts = lab.inbound.counts();
    assert!(counts.repaired > 200, "{counts:?}");
    assert_eq!((lab.silent, counts.dropouts), (0, 0), "{counts:?}");
    assert!(lab.jumps.is_empty());
    let delay = lab.inbound.delay_ns(lab.now).unwrap() / MS;
    assert!((255..=285).contains(&delay), "{delay} ms");
    // Copies cost about what was lost.
    assert!(lab.copies < lab.next as u64 * 2 / 100, "{}", lab.copies);
}

#[test]
fn a_cellular_line_with_breaks_makes_no_dropout_at_safe() {
    let lossy = || Way {
        loss: 0.01,
        burst: 10.0,
        outage: (30 * SECOND, 150 * MS),
        jitter: 10 * MS,
        ..Way::new(40 * MS)
    };
    let mut lab = Lab::preset(lossy(), lossy(), Preset::Safe);
    lab.run(minutes() * 60_000);
    let counts = lab.inbound.counts();
    assert!(counts.repaired > 1000, "{counts:?}");
    assert_eq!((lab.silent, counts.dropouts), (0, 0), "{counts:?}");
}

#[test]
fn packets_out_of_order_are_waited_for_and_hardly_asked_for() {
    let stray = Way {
        jitter: 40 * MS,
        disorder: 0.05,
        ..Way::new(20 * MS)
    };
    let mut lab = Lab::preset(stray, Way::new(20 * MS), Preset::Normal);
    lab.run(minutes() * 60_000);
    let counts = lab.inbound.counts();
    assert_eq!((lab.silent, counts.dropouts), (0, 0), "{counts:?}");
    assert!(counts.out_of_order > 5000);
    assert!(counts.asked * 100 < lab.next as u64, "{counts:?}");
}

#[test]
fn a_path_60_ms_longer_and_back_is_not_heard_at_normal() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    lab.run(60_000);
    lab.there.delay += 60 * MS;
    lab.run(60_000);
    lab.there.delay -= 60 * MS;
    lab.there.last = i64::MIN;
    lab.run(60_000);
    assert_eq!(lab.silent, 0);
    assert!(lab.jumps.is_empty(), "{:?}", lab.jumps);
    assert_eq!(lab.inbound.restarts(), 0);
    // The longer round trip left less than half the cover, so the delay
    // grew, slowly: 30 ms in a minute at the most, and never back.
    let delay = lab.inbound.delay_ns(lab.now).unwrap() / MS;
    assert!((230..=291).contains(&delay), "{delay} ms");
}

/// Until the round trip is known, a copy that comes soon may not be taken for
/// a packet out of order: what is lost later would be asked for late, for as
/// long as that is remembered, and a copy lost too would not be asked for
/// again in time.
#[test]
fn copies_before_the_round_trip_is_known_do_not_make_it_ask_late() {
    // The first copy this long after the packet was missed, and a second.
    for (first, second) in [(24, None), (60, None), (40, Some(62)), (126, Some(62))] {
        let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
        let asked_after = |lab: &mut Lab, lost: u32, from: u32, to: u32, trip, copies: &[u32]| {
            let mut asked = None;
            for n in from..to {
                let now = lab.now + n as i64 * MS;
                if n != lost {
                    let bytes = lab.packet(n);
                    lab.inbound.packet(&bytes, now, trip);
                }
                if copies.contains(&n) {
                    let bytes = lab.packet(lost);
                    lab.inbound.packet(&bytes, now, trip);
                }
                let around = Around {
                    round_trip: trip,
                    ours: None,
                    far_traceable: false,
                    far_sending: true,
                };
                let mut wanted = [0; 256];
                if lab.inbound.tick(now, &around, &mut wanted) > 0 && asked.is_none() {
                    asked = Some(n - lost);
                }
            }
            asked
        };
        let mut copies = vec![11 + first];
        copies.extend(second.map(|second| 11 + first + second));
        let at_first = asked_after(&mut lab, 10, 0, 300, None, &copies);
        assert_eq!(at_first, Some(4), "{first} {second:?}");
        // Known now, and another is lost.
        let later = asked_after(&mut lab, 400, 300, 700, Some((45 * MS, 5 * MS)), &[]);
        assert_eq!(later, Some(4), "{first} {second:?}");
    }
}

#[test]
fn a_path_longer_than_the_spare_makes_one_gap() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Short);
    lab.run(60_000);
    assert_eq!(lab.silent, 0);
    lab.there.delay += 100 * MS;
    lab.run(120_000);
    assert_eq!((lab.gaps, lab.jumps.len()), (1, 1), "{:?}", lab.jumps);
    assert_eq!(lab.inbound.restarts(), 0);
}

#[test]
fn a_cut_is_repaired_or_is_one_gap_and_then_goes_on() {
    for (cut, gaps) in [(100, 0), (1_000, 1), (28_000, 1)] {
        let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
        lab.run(30_000);
        lab.there.outage = (1, i64::MAX);
        lab.run(cut);
        lab.there.outage = (i64::MAX, 0);
        lab.run(500);
        let silent = lab.silent;
        lab.run(20_000);
        assert_eq!(lab.silent, silent, "a cut of {cut} ms: back within 0.5 s");
        assert_eq!(lab.gaps, gaps, "a cut of {cut} ms");
        assert!(lab.jumps.is_empty(), "{:?}", lab.jumps);
    }
}

#[test]
fn a_fast_and_wandering_sender_is_followed_at_a_steady_delay() {
    let jittery = Way {
        jitter: 5 * MS,
        ..Way::new(20 * MS)
    };
    let mut lab = Lab::preset(jittery, Way::new(20 * MS), Preset::Normal);
    // 50 ppm fast, and 1 ppm either way over ten minutes.
    lab.ppm = Box::new(|now| 50.0 + (now as f64 / (600.0 * 1e9) * std::f64::consts::TAU).sin());
    lab.run(120_000);
    let (mut least, mut most) = (f64::MAX, f64::MIN);
    for _ in 0..minutes() * 60 {
        lab.run(1_000);
        least = least.min(lab.behind_ms());
        most = most.max(lab.behind_ms());
    }
    assert_eq!(lab.silent, 0);
    assert!(most - least < 2.0, "{least} to {most} ms");
    let ppm = lab.inbound.far_ppm().unwrap();
    assert!((ppm - 50.0).abs() < 3.0, "{ppm}");
}

#[test]
fn on_common_time_audio_plays_at_its_timestamp_plus_the_delay() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    // Both ends' PTP: the sender's stream time is that time exactly.
    let ptp = ClockModel {
        local_ref: lab.now,
        ptp_ref: (lab.first as i128 * SECOND as i128 / 48_000) as i64,
        drift: 0.0,
    };
    lab.ours = Some(OurTime {
        model: ptp,
        traceable: true,
    });
    lab.far_traceable = true;
    lab.run(30_000);
    assert!(lab.inbound.on_common_time());
    // Two round trips and 150 ms, and the 20 ms the path takes.
    let behind = lab.behind_ms();
    let delay = lab.inbound.delay_ns(lab.now).unwrap() as f64 / MS as f64;
    assert!((behind - delay - 1.0).abs() < 1.5, "{behind}, {delay}");
    assert!((249.0..253.0).contains(&delay), "{delay}");

    // The far end loses its GNSS: the same audio, by its own rate now.
    lab.far_traceable = false;
    lab.run(30_000);
    assert!(!lab.inbound.on_common_time());
    assert_eq!(lab.silent, 0);
    assert!(lab.jumps.is_empty(), "{:?}", lab.jumps);
    assert!((lab.behind_ms() - behind).abs() < 1.5);
}

#[test]
fn a_far_clock_that_claims_too_much_is_not_believed() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    lab.ours = Some(OurTime {
        model: ClockModel {
            local_ref: lab.now,
            ptp_ref: (lab.first as i128 * SECOND as i128 / 48_000) as i64,
            drift: 0.0,
        },
        traceable: true,
    });
    lab.far_traceable = true;
    lab.ppm = Box::new(|_| 40.0);
    lab.run(30_000);
    assert!(lab.inbound.on_common_time());
    lab.run(120_000);
    assert!(!lab.inbound.on_common_time());
    assert!(lab.inbound.is_distrusted());
    lab.run(30_000);
    assert_eq!(lab.silent, 0);
}

#[test]
fn a_sender_that_restarts_is_played_again_at_the_same_delay() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    lab.run(30_000);
    let delay = lab.inbound.delay_ns(lab.now);
    lab.first = lab.first.wrapping_add(123_456_789 / FRAMES * FRAMES);
    lab.run(1_000);
    let silent = lab.silent;
    lab.run(10_000);
    assert_eq!(lab.silent, silent);
    assert_eq!(lab.inbound.restarts(), 1);
    assert_eq!(lab.inbound.delay_ns(lab.now), delay);
}

#[test]
fn a_packet_of_another_stream_or_size_is_refused() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    let good = lab.packet(0);
    for (at, value) in [(1, 98), (11, 78), (0, 0x40)] {
        let mut bad = good.clone();
        bad[at] = value;
        lab.inbound.packet(&bad, lab.now, None);
    }
    lab.inbound.packet(&good[..good.len() - 6], lab.now, None);
    assert_eq!((lab.inbound.refused(), lab.inbound.arrived()), (4, 0));
}

#[test]
fn the_memory_is_the_designs_table() {
    const KIB: usize = 1024;
    for (channels, ceiling, ring, history) in [
        (2, SECOND, 1024 * KIB, 345 * KIB),
        (2, 2 * SECOND, 2048 * KIB, 690 * KIB),
        (8, 2 * SECOND, 8192 * KIB, 2400 * KIB),
    ] {
        let format = Format::new(Pcm::L24, channels, 48_000, 48, 97, 77);
        let inbound = Inbound::new(format, Choice::default(), ceiling, MEASURE_NS);
        let (audio, repair) = inbound.memory();
        assert_eq!(audio, ring);
        assert!(repair <= 80 * KIB, "{repair}");
        let kept = Outbound::new(format, ceiling).memory();
        assert!(kept <= history, "{channels} ch: {kept}");
    }
}

/// What the far end describes, within what is taken by default, can't make
/// this end take more than the table says.
#[test]
fn no_format_that_is_taken_needs_more_memory_than_the_defaults_say() {
    use super::{DEFAULT_TAKES_CHANNELS, DEFAULT_TAKES_RATE};
    use anyway_link_core::wire::SAMPLE_RATES;
    let most = DEFAULT_TAKES_CHANNELS as u64 * DEFAULT_TAKES_RATE as u64;
    let mut tried = 0;
    for pcm in [Pcm::L16, Pcm::L24] {
        for channels in 1..=DEFAULT_TAKES_CHANNELS {
            for rate in SAMPLE_RATES {
                // The shortest packets there may be need the longest account.
                for frames in [rate * 9 / 10_000 + 1, rate / 1000, rate / 250] {
                    let format = Format::new(pcm, channels, rate, frames as u16, 97, 1);
                    if !format.is_valid() || format.samples_per_second() > most {
                        continue;
                    }
                    tried += 1;
                    let inbound = Inbound::new(format, Choice::default(), CEILING_NS, MEASURE_NS);
                    let (audio, repair) = inbound.memory();
                    assert!(audio <= 8 << 20, "{format:?}: {audio}");
                    assert!(repair <= 150 << 10, "{format:?}: {repair}");
                }
            }
        }
    }
    assert!(tried > 40, "{tried}");
}

/// The line holds everything back for this long, and then lets it go.
fn hold_back(lab: &mut Lab, ms: i64) {
    let usual = lab.there.delay;
    for left in (0..ms).rev() {
        lab.there.delay = usual + left * MS;
        lab.run(1);
    }
    lab.there.delay = usual;
    lab.run(2_000);
}

#[test]
fn a_dropout_is_counted_when_it_is_heard_and_only_then() {
    // Held back for longer than the delay by 10 ms: a player that reads each
    // frame when it is due misses some, one that reads 20 ms later none.
    for (reads_late, tells, heard) in [(0, true, 1), (20, true, 0), (0, false, 1)] {
        let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
        (lab.reads_late, lab.tells) = (reads_late, tells);
        lab.run(20_000);
        let delay = lab.inbound.delay_ns(lab.now).unwrap() / MS;
        hold_back(&mut lab, delay + 10);
        let counts = lab.inbound.counts();
        assert_eq!(lab.gaps, heard, "read {reads_late} ms late");
        assert_eq!(
            counts.dropouts, heard,
            "read {reads_late} ms late: {counts:?}"
        );
        assert_eq!(counts.lost, 0, "late, and not lost");
    }
}

#[test]
fn a_player_that_stopped_does_not_stop_the_count() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    lab.run(20_000);
    // It says nothing any more, and stays where it was.
    lab.tells = false;
    lab.run(5_000);
    let delay = lab.inbound.delay_ns(lab.now).unwrap() / MS;
    hold_back(&mut lab, delay + 10);
    assert_eq!(lab.inbound.counts().dropouts, 1);
}

#[test]
fn the_margin_is_what_the_latest_packet_left_of_the_delay() {
    let mut lab = Lab::preset(Way::new(20 * MS), Way::new(20 * MS), Preset::Normal);
    lab.run(20_000);
    let margin = |lab: &Lab| lab.inbound.margin_ns(lab.now).unwrap() / MS;
    let delay = lab.inbound.delay_ns(lab.now).unwrap() / MS;
    assert!((delay - margin(&lab)).abs() <= 1, "{}", margin(&lab));
    let usual = lab.there.delay;
    for left in (0..100).rev() {
        lab.there.delay = usual + left * MS;
        lab.run(1);
    }
    lab.there.delay = usual;
    lab.run(500);
    let left = margin(&lab);
    assert!((delay - 102..=delay - 98).contains(&left), "{left}");
    // And it is forgotten.
    lab.run(3_000);
    let now = lab.inbound.delay_ns(lab.now).unwrap() / MS;
    assert!((now - margin(&lab)).abs() <= 1, "{} of {now}", margin(&lab));
}
