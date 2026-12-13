// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a playout says it played, against a script of packet arrivals and
//! sound card reads: every run of silence with its exact length and start,
//! at 64-, 128- and 512-frame blocks, at the stream's rate and at another.
//!
//! No sockets and no sound card. A model, written here and independent of
//! the playout, says which device frames were silence: device frame k
//! plays the stream frame at its read position, and is silence when that
//! frame's packet had not been taken by the receiver when k's block was
//! made. The playout's own count must agree with the model frame for
//! frame, and where the model's answer does not depend on the block size,
//! neither may the playout's.

use std::collections::HashMap;

use paradiso::delivery::{DeliveryCounts, SilenceCause, SilenceRun};
use paradiso::playout::Playout;
use paradiso::proto::pcm::Encoding;
use paradiso::receiver::{ReceiveCounts, Receiver, ReceiverConfig, ReceiverStats};
use paradiso::sender::Packetizer;

const RATE: u32 = 48_000;
const PACKET: u32 = 48;
/// The link offset, in stream frames: 30 ms, enough for the lead, the
/// largest block, a packet's length, its transit and the resampler's reach.
const OFFSET: f64 = 1440.0;
/// How long before its first frame plays the card asks for a block: more
/// than the largest block (512 frames at 44.1 kHz is 11.6 ms), so that it
/// is the same for every block size.
const LEAD_S: f64 = 0.012;
const TRANSIT_S: f64 = 0.001;
/// Where the stream is, in frames, at local time 0: not a whole frame, so
/// that no read position at 44.1 kHz falls on one.
const PHASE: f64 = 0.3;
/// When the card starts.
const START_S: f64 = 0.25;
/// The stream's first timestamp: it wraps 0.6 s in.
const FIRST: u32 = u32::MAX - 30_000;
const SEQUENCE: u16 = 60_000;
const SSRC: u32 = 0x1234;
const BLOCKS: [usize; 3] = [64, 128, 512];
const DEVICE_RATES: [u32; 2] = [48_000, 44_100];

/// One packet as sent, and when it arrives.
#[derive(Clone)]
struct Sent {
    arrival_s: f64,
    ssrc: u32,
    sequence: u16,
    /// Frames since the stream began (its timestamp less `FIRST`).
    frame: u32,
}

/// What the sender and the network do.
struct Script {
    seconds: f64,
    packets: Vec<Sent>,
}

fn normal_arrival(index: u32) -> f64 {
    ((index + 1) * PACKET) as f64 / RATE as f64 + TRANSIT_S
}

impl Script {
    /// A steady stream of `seconds`, a packet each millisecond.
    fn steady(seconds: f64) -> Script {
        let count = (seconds * 1000.0) as u32 + 50;
        let packets = (0..count)
            .map(|index| Sent {
                arrival_s: normal_arrival(index),
                ssrc: SSRC,
                sequence: SEQUENCE.wrapping_add(index as u16),
                frame: index * PACKET,
            })
            .collect();
        Script { seconds, packets }
    }

    fn index_of(&self, frame: u32) -> usize {
        self.packets.iter().position(|p| p.frame == frame).unwrap()
    }

    /// The packets of these milliseconds never arrive.
    fn lose(mut self, from_ms: u32, ms: u32) -> Script {
        self.packets
            .retain(|p| !(from_ms * PACKET..(from_ms + ms) * PACKET).contains(&p.frame));
        self
    }

    /// The packets of frames `from..to` (whole packets) all arrive at `at_s`.
    fn hold(mut self, from: u32, to: u32, at_s: f64) -> Script {
        for p in &mut self.packets {
            if (from..to).contains(&p.frame) {
                p.arrival_s = at_s;
            }
        }
        self
    }

    /// The sender is down for `gap_ms` from `from_ms`, then comes back as
    /// `change` says, its timestamps still those of the media clock.
    fn restart(mut self, from_ms: u32, gap_ms: u32, change: impl Fn(&mut Sent)) -> Script {
        self.packets
            .retain(|p| !(from_ms * PACKET..(from_ms + gap_ms) * PACKET).contains(&p.frame));
        for p in &mut self.packets {
            if p.frame >= from_ms * PACKET {
                change(p);
            }
        }
        self
    }
}

/// What the playout said, and what the model says.
struct Outcome {
    runs: Vec<SilenceRun>,
    missed: u64,
    counts: DeliveryCounts,
    receive: ReceiveCounts,
    legacy: ReceiverStats,
    model: Vec<ModelRun>,
    resyncs: u64,
    /// The reader's own underrun count, which `PlayerStats` reported as
    /// frames played as silence before.
    underruns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ModelRun {
    start_frame: u64,
    frames: u64,
    media_start: u32,
    media_frames: u32,
    start_local_ns: i64,
}

/// How many device frames a script is played for: the same at every
/// block size, and ending before the stream does.
fn device_frames(seconds: f64, device_rate: u32) -> u64 {
    ((seconds - START_S - 0.1) * device_rate as f64 / 512.0) as u64 * 512
}

fn play_s(block_start: u64, device_rate: u32) -> f64 {
    START_S + block_start as f64 / device_rate as f64
}

fn local_ns(seconds: f64) -> i64 {
    (seconds * 1e9).round() as i64
}

/// The stream frame (since `FIRST`) device frame k reads.
fn read_frame(k: u64, device_rate: u32) -> u32 {
    ((START_S + k as f64 / device_rate as f64) * RATE as f64 + PHASE - OFFSET).floor() as u32
}

fn run(script: &Script, device_rate: u32, block: usize) -> Outcome {
    let mut receiver = Receiver::new(ReceiverConfig {
        payload_type: 97,
        encoding: Encoding::L24,
        channels: 1,
        sample_rate: RATE,
        capacity_frames: 24_000,
    });
    let mut reader = receiver.reader();
    let counts = receiver.counts_reader();
    let mut playout = Playout::new(1, RATE, device_rate);
    let log = playout.delivery();
    let mut cursor = log.cursor();

    let mut packets = script.packets.clone();
    packets.sort_by(|a, b| a.arrival_s.total_cmp(&b.arrival_s));
    let mut bytes = Vec::new();
    let audio = [0.25f32; PACKET as usize];
    let mut next = 0;
    // When each packet, by its first frame, was taken.
    let mut taken: HashMap<u32, f64> = HashMap::new();

    let blocks = device_frames(script.seconds, device_rate) / block as u64;
    let mut out = vec![0f32; block];
    let mut runs = Vec::new();
    for n in 0..blocks {
        let play = play_s(n * block as u64, device_rate);
        let render = play - LEAD_S;
        while next < packets.len() && packets[next].arrival_s <= render {
            let p = &packets[next];
            Packetizer::new(97, Encoding::L24, 1, p.ssrc, p.sequence).packet(
                FIRST.wrapping_add(p.frame),
                &audio,
                &mut bytes,
            );
            if let Ok(Some(_)) = receiver.push(&bytes, local_ns(p.arrival_s), None) {
                taken.entry(p.frame).or_insert(p.arrival_s);
            }
            next += 1;
        }
        let target = play * RATE as f64 + PHASE - OFFSET;
        let whole = target.floor();
        playout.render_timed(
            &mut reader,
            (FIRST.wrapping_add(whole as u32), target - whole),
            &mut out,
            local_ns(play),
        );
        runs.extend(std::iter::from_fn(|| cursor.next_run()));
    }

    // The model: which device frames were silence.
    let mut model: Vec<ModelRun> = Vec::new();
    let mut open: Option<ModelRun> = None;
    for k in 0..blocks * block as u64 {
        let block_start = k - k % block as u64;
        let render = play_s(block_start, device_rate) - LEAD_S;
        let frame = read_frame(k, device_rate);
        let held = taken
            .get(&(frame - frame % PACKET))
            .is_some_and(|at| *at <= render);
        match (&mut open, held) {
            (None, false) => {
                open = Some(ModelRun {
                    start_frame: k,
                    frames: 1,
                    media_start: FIRST.wrapping_add(frame),
                    media_frames: 1,
                    start_local_ns: local_ns(play_s(block_start, device_rate))
                        + ((k - block_start) as f64 * 1e9 / device_rate as f64).round() as i64,
                })
            }
            (Some(run), false) => {
                run.frames += 1;
                run.media_frames = FIRST.wrapping_add(frame + 1).wrapping_sub(run.media_start);
            }
            (Some(_), true) => model.push(open.take().unwrap()),
            (None, true) => {}
        }
    }
    // A run still going at the end is not in the log yet.
    if let Some(open) = open {
        let counts = log.counts().open.expect("the playout is in silence too");
        assert_eq!(
            (counts.start_frame, counts.frames),
            (open.start_frame, open.frames)
        );
    }

    Outcome {
        runs,
        missed: cursor.missed(),
        counts: log.counts(),
        receive: counts.read(),
        legacy: receiver.stats(),
        model,
        resyncs: playout.stats().resyncs,
        underruns: reader.underrun_frames(),
    }
}

/// Runs the script at every block size and device rate, checks the
/// playout against the model each time and across block sizes, and hands
/// back the outcome for each device rate (at 512-frame blocks).
fn check(script: impl Fn(u32) -> Script) -> Vec<(u32, Outcome)> {
    let mut results = Vec::new();
    for device_rate in DEVICE_RATES {
        let script = script(device_rate);
        let outcomes: Vec<Outcome> = BLOCKS
            .iter()
            .map(|block| run(&script, device_rate, *block))
            .collect();
        for (outcome, block) in outcomes.iter().zip(BLOCKS) {
            let at = format!("{device_rate} Hz, {block}-frame blocks");
            assert_eq!(outcome.resyncs, 0, "{at}");
            assert_eq!(outcome.missed, 0, "{at}");
            let c = outcome.counts;
            assert_eq!(c.audio_frames + c.silent_frames, c.delivered_frames, "{at}");
            let logged: Vec<ModelRun> = outcome
                .runs
                .iter()
                .map(|r| ModelRun {
                    start_frame: r.start_frame,
                    frames: r.frames,
                    media_start: r.media_start.expect("read from the stream"),
                    media_frames: r.media_frames,
                    start_local_ns: r.start_local_ns.expect("timed"),
                })
                .collect();
            assert_eq!(logged, outcome.model, "{at}: the playout against the model");
            let silent: u64 = outcome.runs.iter().map(|r| r.frames).sum::<u64>()
                + c.open.map_or(0, |open| open.frames);
            assert_eq!(silent, c.silent_frames, "{at}");
            // One playout on the ring: what it says came late is what the
            // receiver found late.
            assert_eq!(c.arrived_late_frames, outcome.receive.late_frames, "{at}");
        }
        // Not a frame's difference between block sizes.
        let first = &outcomes[0];
        for (outcome, block) in outcomes.iter().zip(BLOCKS).skip(1) {
            // Each block's time is rounded to the nanosecond, and each
            // frame's time from it: the times may differ by 1 ns.
            let untimed = |runs: &[SilenceRun]| -> Vec<SilenceRun> {
                runs.iter()
                    .map(|r| {
                        let mut r = *r;
                        r.start_local_ns = None;
                        r
                    })
                    .collect()
            };
            assert_eq!(
                untimed(&outcome.runs),
                untimed(&first.runs),
                "{device_rate} Hz: {block}-frame blocks against 64"
            );
            for (a, b) in outcome.runs.iter().zip(&first.runs) {
                let (a, b) = (a.start_local_ns.unwrap(), b.start_local_ns.unwrap());
                assert!((a - b).abs() <= 1, "{device_rate} Hz: {a} against {b}");
            }
            assert_eq!(outcome.counts.silent_frames, first.counts.silent_frames);
            // The packets taken differ only by when the last block was made.
            let what = |r: &ReceiveCounts| {
                [
                    r.lost,
                    r.late,
                    r.late_frames,
                    r.reordered,
                    r.duplicates,
                    r.too_late,
                    r.ssrc_changes,
                    r.sequence_restarts,
                    r.timestamp_jumps,
                ]
            };
            assert_eq!(what(&outcome.receive), what(&first.receive));
        }
        results.push((device_rate, outcomes.into_iter().next_back().unwrap()));
    }
    results
}

/// The device frame that reads stream frame `frame` first.
fn first_reading(frame: u32, device_rate: u32) -> u64 {
    (0..)
        .find(|k| read_frame(*k, device_rate) >= frame)
        .unwrap()
}

const OUTAGES_MS: [u32; 9] = [5, 14, 19, 20, 23, 26, 30, 300, 1300];

#[test]
fn an_outage_of_lost_packets_is_reported_exactly_at_every_block_size() {
    for ms in OUTAGES_MS {
        let from_ms = 1000;
        for (device_rate, outcome) in
            check(|_| Script::steady(2.5 + ms as f64 / 1000.0).lose(from_ms, ms))
        {
            let at = format!("{ms} ms at {device_rate} Hz");
            let [run] = outcome.runs[..] else {
                panic!("{at}: {:?}", outcome.runs)
            };
            let hole = from_ms * PACKET;
            let start = first_reading(hole, device_rate);
            let end = first_reading(hole + ms * PACKET, device_rate);
            assert_eq!(run.start_frame, start, "{at}");
            assert_eq!(run.frames, end - start, "{at}");
            let read = FIRST.wrapping_add(read_frame(start, device_rate));
            assert_eq!(run.media_start, Some(read), "{at}");
            if device_rate == RATE {
                assert_eq!(read, FIRST.wrapping_add(hole), "{at}");
            }
            let due = START_S + start as f64 / device_rate as f64;
            assert!(
                (run.start_local_ns.unwrap() - local_ns(due)).abs() <= 1,
                "{at}"
            );
            if device_rate == RATE {
                // At the stream's rate, a frame of silence per frame lost.
                assert_eq!(run.frames, (ms * PACKET) as u64, "{at}");
                assert_eq!(run.media_frames, ms * PACKET, "{at}");
                // A dropout of 20 ms or more, by default.
                let c = outcome.counts;
                assert_eq!(c.long_run_threshold, 960, "{at}");
                let long = (ms >= 20) as u64;
                assert_eq!((c.long_runs, c.long_run_frames), (long, long * run.frames));
            } else {
                let exact = ms as f64 * device_rate as f64 / 1000.0;
                assert!(
                    (run.frames as f64 - exact).abs() < 1.0,
                    "{at}: {}",
                    run.frames
                );
            }
            assert_eq!(run.cause, SilenceCause::Missing, "{at}");
            assert_eq!(run.late_frames, 0, "{at}");
            // What was reported before: frames read before they came,
            // reads overlapping. It misses a short outage altogether (its
            // frames are behind the newest when read) and overstates a
            // long one.
            match ms {
                5 => assert_eq!(outcome.underruns, 0, "{at}"),
                1300 => assert!(outcome.underruns > run.frames, "{at}"),
                _ => {}
            }
            assert_eq!(run.missing_frames, run.media_frames, "{at}");
            let r = outcome.receive;
            assert_eq!((r.lost, r.late, r.restarts()), (ms as u64, 0, 0), "{at}");
            assert_eq!(outcome.legacy.lost, ms as u64, "{at}");
        }
    }
}

/// A device frame where every block size starts a block, late enough for
/// the longest stall to begin after the card starts. At 48 kHz it reads a
/// stream frame at the start of a packet.
const COMMON: u64 = 1536 * 62;

/// Packets held back by the network and let go together just before a
/// block that every block size makes at the same moment, so that the
/// silence the card plays is the same at each.
fn stall(device_rate: u32, ms: u32) -> (Script, u32) {
    let common = COMMON;
    let first_audio = read_frame(common, device_rate);
    let from = (first_audio - ms * PACKET) / PACKET * PACKET;
    // Beyond what the block at `common` needs, so that nothing after the
    // stall arrives before it.
    let to = (first_audio + 960).div_ceil(PACKET) * PACKET;
    let at_s = play_s(common, device_rate) - LEAD_S - 1e-6;
    let script = Script::steady(3.0).hold(from, to, at_s);
    (script, from)
}

#[test]
fn late_packets_play_as_silence_with_none_lost() {
    for ms in OUTAGES_MS {
        for (device_rate, outcome) in check(|device_rate| stall(device_rate, ms).0) {
            let at = format!("{ms} ms late at {device_rate} Hz");
            let [run] = outcome.runs[..] else {
                panic!("{at}: {:?}", outcome.runs)
            };
            let (_, from) = stall(device_rate, ms);
            let start = first_reading(from, device_rate);
            assert_eq!(run.start_frame, start, "{at}");
            // The first stream frame read in it: at 44.1 kHz the read
            // position steps by more than a frame, and may step over
            // `from` itself.
            let read = FIRST.wrapping_add(read_frame(start, device_rate));
            assert_eq!(run.media_start, Some(read), "{at}");
            if device_rate == RATE {
                assert_eq!(run.frames, (ms * PACKET) as u64, "{at}");
            }
            assert_eq!(run.cause, SilenceCause::Late, "{at}");
            if ms <= 300 {
                assert_eq!(run.missing_frames, 0, "{at}");
                assert_eq!(run.late_frames, run.media_frames, "{at}");
            } else {
                // Longer than the ring holds (0.68 s): its oldest frames
                // were overwritten before it ended.
                assert!(run.late_frames > 0 && run.late_frames < 32_768, "{at}");
                assert_eq!(
                    run.late_frames + run.missing_frames,
                    run.media_frames,
                    "{at}"
                );
            }
            let r = outcome.receive;
            assert_eq!((r.lost, r.restarts(), r.too_late), (0, 0, 0), "{at}");
            // Every packet whose audio had begun to play when it came.
            let played = read_frame(COMMON, device_rate);
            let late = (played - from).div_ceil(PACKET) as u64;
            assert_eq!(r.late, late, "{at}");
            assert_eq!(r.late_frames, (played - from) as u64, "{at}");
        }
    }
}

#[test]
fn a_packet_that_comes_after_its_run_has_ended_was_missing_then_late() {
    // 40 ms late: 10 ms after its audio was due, and after the audio
    // after it had played.
    for (device_rate, outcome) in check(|_| {
        let mut script = Script::steady(2.5);
        let index = script.index_of(1000 * PACKET);
        script.packets[index].arrival_s += 0.040;
        script
    }) {
        let at = format!("{device_rate} Hz");
        let [run] = outcome.runs[..] else {
            panic!("{at}: {:?}", outcome.runs)
        };
        // As known when the run ended: not there.
        assert_eq!(run.cause, SilenceCause::Missing, "{at}");
        assert_eq!(run.late_frames, 0, "{at}");
        assert_eq!(run.missing_frames, run.media_frames, "{at}");
        if device_rate == RATE {
            assert_eq!((run.frames, run.media_frames), (48, 48), "{at}");
        }
        // And then it came.
        let r = outcome.receive;
        assert_eq!((r.lost, r.late, r.late_frames), (0, 1, 48), "{at}");
        assert_eq!(outcome.counts.arrived_late_frames, 48, "{at}");
    }
}

#[test]
fn a_reorder_the_offset_covers_plays_no_silence() {
    for (device_rate, outcome) in check(|_| {
        let mut script = Script::steady(2.0);
        for frame in [48_000, 60_000] {
            let index = script.index_of(frame);
            script.packets[index].arrival_s = script.packets[index + 1].arrival_s + 1e-6;
        }
        script
    }) {
        assert!(
            outcome.runs.is_empty(),
            "{device_rate} Hz: {:?}",
            outcome.runs
        );
        assert_eq!(outcome.counts.silent_frames, 0);
        let r = outcome.receive;
        assert_eq!((r.lost, r.reordered, r.duplicates, r.late), (0, 2, 0, 0));
    }
}

#[test]
fn duplicates_play_no_silence_and_are_counted_as_duplicates() {
    for (device_rate, outcome) in check(|_| {
        let mut script = Script::steady(2.0);
        for frame in [48_000, 72_000] {
            let mut again = script.packets[script.index_of(frame)].clone();
            again.arrival_s += 0.0005;
            script.packets.push(again);
        }
        script
    }) {
        assert!(
            outcome.runs.is_empty(),
            "{device_rate} Hz: {:?}",
            outcome.runs
        );
        let r = outcome.receive;
        assert_eq!((r.lost, r.reordered, r.duplicates, r.late), (0, 0, 2, 0));
        // The old counts take each as reordered.
        assert_eq!(outcome.legacy.reordered, 2);
    }
}

#[test]
fn a_sender_restarting_with_a_new_ssrc_is_a_restart_with_its_real_silence() {
    for gap_ms in [0, 100] {
        for (device_rate, outcome) in check(|_| {
            Script::steady(2.5).restart(1000, gap_ms, |p| {
                p.ssrc = 0x9999;
                p.sequence = p.sequence.wrapping_add(12_345);
            })
        }) {
            let at = format!("gap {gap_ms} ms at {device_rate} Hz");
            let [run] = outcome.runs[..] else {
                panic!("{at}: {:?}", outcome.runs)
            };
            assert_eq!(run.cause, SilenceCause::SenderRestart, "{at}");
            // The new sender is followed after 50 of its packets: the
            // first 49 are not played.
            let first_new = (1000 + gap_ms + 49) * PACKET;
            assert_eq!(
                run.media_start,
                Some(FIRST.wrapping_add(1000 * PACKET)),
                "{at}"
            );
            assert_eq!(
                run.frames,
                first_reading(first_new, device_rate) - first_reading(1000 * PACKET, device_rate),
                "{at}"
            );
            let r = outcome.receive;
            assert_eq!((r.ssrc_changes, r.lost, r.restarts()), (1, 0, 1), "{at}");
            assert_eq!(outcome.legacy.lost, 0, "{at}");
        }
    }
}

#[test]
fn a_sender_restarting_with_new_sequence_numbers_is_a_restart_with_its_real_silence() {
    // With no time lost the restart plays no silence; 100 ms down plays
    // 100 ms.
    for gap_ms in [0, 100] {
        for (device_rate, outcome) in check(|_| {
            Script::steady(2.5).restart(1000, gap_ms, |p| {
                p.sequence = p.sequence.wrapping_add(20_000);
            })
        }) {
            let at = format!("gap {gap_ms} ms at {device_rate} Hz");
            let r = outcome.receive;
            assert_eq!(
                (r.sequence_restarts, r.lost, r.restarts()),
                (1, 0, 1),
                "{at}"
            );
            // The old count takes the jump as loss.
            assert_eq!(outcome.legacy.lost, 20_000 + gap_ms as u64, "{at}");
            if gap_ms == 0 {
                assert!(outcome.runs.is_empty(), "{at}: {:?}", outcome.runs);
                continue;
            }
            let [run] = outcome.runs[..] else {
                panic!("{at}: {:?}", outcome.runs)
            };
            assert_eq!(run.cause, SilenceCause::SenderRestart, "{at}");
            let hole = 1000 * PACKET;
            assert_eq!(
                run.frames,
                first_reading(hole + gap_ms * PACKET, device_rate)
                    - first_reading(hole, device_rate),
                "{at}"
            );
            if device_rate == RATE {
                assert_eq!(run.frames, (gap_ms * PACKET) as u64, "{at}");
            }
        }
    }
}

#[test]
fn timestamps_that_jump_with_the_sequence_in_order_are_a_restart() {
    // Paradiso's own sender after a stall: the next sequence number, the
    // timestamp of now.
    for (device_rate, outcome) in check(|_| {
        Script::steady(2.5).restart(1000, 100, |p| {
            p.sequence = p.sequence.wrapping_sub(100);
        })
    }) {
        let r = outcome.receive;
        assert_eq!((r.timestamp_jumps, r.lost, r.restarts()), (1, 0, 1));
        assert_eq!(outcome.legacy.lost, 0);
        let [run] = outcome.runs[..] else {
            panic!("{device_rate} Hz: {:?}", outcome.runs)
        };
        assert_eq!(run.cause, SilenceCause::SenderRestart);
        if device_rate == RATE {
            assert_eq!(run.frames, 100 * PACKET as u64);
        }
    }
}

#[test]
fn a_stream_not_started_and_one_that_stops_say_so() {
    // The card starts at 0.25 s; the stream's first packet comes 0.5 s in
    // and its last 1.5 s in.
    for device_rate in DEVICE_RATES {
        for block in BLOCKS {
            let mut script = Script::steady(2.0).lose(0, 500);
            script.packets.retain(|p| p.frame < 1500 * PACKET);
            let mut receiver = Receiver::new(ReceiverConfig {
                payload_type: 97,
                encoding: Encoding::L24,
                channels: 1,
                sample_rate: RATE,
                capacity_frames: 24_000,
            });
            let mut reader = receiver.reader();
            let mut playout = Playout::new(1, RATE, device_rate);
            let log = playout.delivery();
            let mut bytes = Vec::new();
            let mut next = 0;
            let blocks = device_frames(2.0, device_rate) / block as u64;
            let mut out = vec![0f32; block];
            for n in 0..blocks {
                let play = play_s(n * block as u64, device_rate);
                while next < script.packets.len() && script.packets[next].arrival_s <= play - LEAD_S
                {
                    let p = &script.packets[next];
                    Packetizer::new(97, Encoding::L24, 1, p.ssrc, p.sequence).packet(
                        FIRST.wrapping_add(p.frame),
                        &[0.25; PACKET as usize],
                        &mut bytes,
                    );
                    receiver.push(&bytes, 0, None).unwrap();
                    next += 1;
                }
                let target = play * RATE as f64 + PHASE - OFFSET;
                let whole = target.floor();
                playout.render_timed(
                    &mut reader,
                    (FIRST.wrapping_add(whole as u32), target - whole),
                    &mut out,
                    local_ns(play),
                );
            }
            let at = format!("{device_rate} Hz, {block}-frame blocks");
            let open = log.counts().open.expect("silent at the end");
            assert_eq!(
                open.media_start,
                Some(FIRST.wrapping_add(1500 * PACKET)),
                "{at}"
            );
            playout.end_silence();
            let mut cursor = log.cursor();
            let begun = cursor.next_run().unwrap();
            assert_eq!(begun.cause, SilenceCause::NotStarted, "{at}");
            assert_eq!(
                (begun.start_frame, begun.frames),
                (0, first_reading(500 * PACKET, device_rate)),
                "{at}"
            );
            let stopped = cursor.next_run().unwrap();
            assert_eq!(stopped.cause, SilenceCause::Stopped, "{at}");
            assert_eq!(
                stopped.start_frame,
                first_reading(1500 * PACKET, device_rate),
                "{at}"
            );
            assert_eq!(cursor.next_run(), None);
            let counts = log.counts();
            assert_eq!(counts.open, None);
            assert_eq!(
                counts.silent_frames_for(SilenceCause::Stopped),
                stopped.frames
            );
        }
    }
}

/// A sender that pauses 300 ms and comes back with its sequence numbers
/// in order and its timestamps those of now, played 500 ms behind: the
/// restart is known before the silence begins, at every output rate and
/// block size. It pauses 1.001 s in, off the 1/300 s grid on which 44.1
/// and 48 kHz frames line up.
#[test]
fn a_restart_known_before_its_silence_is_a_restart_at_every_rate() {
    const DELAY_S: f64 = 0.5;
    for device_rate in [44_100, 48_000, 88_200, 96_000] {
        // Where the read grid falls against the end of the old stream:
        // at 44.1 kHz it steps over a frame in eleven.
        let cases = [1usize, 32, 512, 4096].into_iter().flat_map(|block| {
            let phases = if block < 512 { 2 } else { 10 };
            (0..phases).map(move |i| (block, i as f64 / phases as f64))
        });
        for (block, phase) in cases {
            let at = format!("{device_rate} Hz, {block}-frame blocks, phase {phase}");
            let script = Script::steady(2.0).restart(1001, 300, |p| {
                p.sequence = p.sequence.wrapping_sub(300);
            });
            let mut receiver = Receiver::new(ReceiverConfig {
                payload_type: 97,
                encoding: Encoding::L24,
                channels: 1,
                sample_rate: RATE,
                capacity_frames: 48_000,
            });
            let mut reader = receiver.reader();
            let mut playout = Playout::new(1, RATE, device_rate);
            let log = playout.delivery();
            let mut cursor = log.cursor();
            let lead_s = block as f64 / device_rate as f64 + 0.001;
            let mut bytes = Vec::new();
            let mut next = 0;
            let blocks = ((1.9 - START_S) * device_rate as f64) as u64 / block as u64;
            let mut out = vec![0f32; block];
            let mut runs = Vec::new();
            for n in 0..blocks {
                let play = play_s(n * block as u64, device_rate);
                while next < script.packets.len() && script.packets[next].arrival_s <= play - lead_s
                {
                    let p = &script.packets[next];
                    Packetizer::new(97, Encoding::L24, 1, p.ssrc, p.sequence).packet(
                        FIRST.wrapping_add(p.frame),
                        &[0.25; PACKET as usize],
                        &mut bytes,
                    );
                    receiver.push(&bytes, 0, None).unwrap();
                    next += 1;
                }
                let target = (play - DELAY_S) * RATE as f64 + phase;
                let whole = target.floor();
                playout.render_timed(
                    &mut reader,
                    (FIRST.wrapping_add(whole as u32), target - whole),
                    &mut out,
                    local_ns(play),
                );
                runs.extend(std::iter::from_fn(|| cursor.next_run()));
            }
            assert_eq!(receiver.counts().timestamp_jumps, 1, "{at}");
            let ended: Vec<_> = runs
                .iter()
                .filter(|r| r.cause != SilenceCause::NotStarted)
                .collect();
            let [run] = ended[..] else {
                panic!("{at}: {runs:?}")
            };
            assert_eq!(run.cause, SilenceCause::SenderRestart, "{at}: {run:?}");
            // 300 ms of the stream; in device frames, as the playout's
            // steering (within 1000 ppm) made it.
            assert!(
                run.media_frames.abs_diff(300 * PACKET) <= 1,
                "{at}: {run:?}"
            );
            let exact = 0.3 * device_rate as f64;
            assert!(
                (run.frames as f64 - exact).abs() <= exact * 1e-3 + 2.0,
                "{at}: {run:?}"
            );
        }
    }
}
