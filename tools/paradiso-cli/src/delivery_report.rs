// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The text `paradiso receive` prints about what was really played, from
//! the library's exact counts ([`paradiso::delivery`]): audio and silence
//! as the sound card was given them, split by cause, the dropouts (runs of
//! silence of at least the threshold, start-up left out), and what the
//! receiver counted of the packets.
//!
//! Everything here is a pure function of numbers, so that the text can be
//! tested: the command reads the counts each second and calls these.
//! Nothing here runs on an audio thread.

use std::sync::Arc;

use paradiso::delivery::{DeliveryCounts, DeliveryLog, RunCursor, SilenceCause, SilenceRun};
use paradiso::receiver::ReceiveCounts;

/// What the sound card was given, as the totals of
/// [`paradiso::delivery::DeliveryCounts`], in device frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Played {
    pub audio_frames: u64,
    /// Ended runs of silence, by cause, in the order of
    /// [`SilenceCause::ALL`].
    pub silence_frames: [u64; SilenceCause::ALL.len()],
    /// Ended runs of at least `threshold_frames`, start-up left out.
    pub long_runs: u64,
    pub long_run_frames: u64,
    /// The silence under way now, if any, and whether it is start-up
    /// silence (nothing has been played yet).
    pub open_frames: u64,
    pub open_startup: bool,
    /// Whether the silence under way is playback held while the stream's
    /// description is read again ([`SilenceCause::AwaitingDescription`]).
    pub open_waiting: bool,
    /// Whether it is playback held after the machine slept
    /// ([`SilenceCause::Sleep`]).
    pub open_asleep: bool,
    /// Whether it is playback held while the network interface was away
    /// ([`SilenceCause::InterfaceAway`]).
    pub open_away: bool,
    /// From this many device frames a run is a dropout.
    pub threshold_frames: u64,
}

impl Played {
    pub fn of(counts: &DeliveryCounts) -> Played {
        Played {
            audio_frames: counts.audio_frames,
            silence_frames: SilenceCause::ALL.map(|cause| counts.silent_frames_for(cause)),
            long_runs: counts.long_runs,
            long_run_frames: counts.long_run_frames,
            open_frames: counts.open.map_or(0, |open| open.frames),
            open_startup: counts.open.is_some() && counts.audio_frames == 0,
            open_waiting: counts.open.is_some_and(|open| open.waiting),
            open_asleep: counts.open.is_some_and(|open| open.asleep),
            open_away: counts.open.is_some_and(|open| open.away),
            threshold_frames: counts.long_run_threshold,
        }
    }

    /// These totals as they stand if the playout stopped now: the run
    /// under way ended, as [`SilenceCause::Stopped`] (or start-up silence
    /// if nothing was played yet, or [`SilenceCause::AwaitingDescription`]
    /// or [`SilenceCause::Sleep`] if playback was held), counted as a
    /// dropout when it is one.
    /// Gives the totals and how many dropouts of them are that run (0 or 1).
    fn ended_now(&self) -> (Played, u64) {
        let mut ended = *self;
        if self.open_frames == 0 {
            return (ended, 0);
        }
        let held = self.open_waiting || self.open_asleep || self.open_away;
        let cause = if self.open_waiting {
            SilenceCause::AwaitingDescription
        } else if self.open_asleep {
            SilenceCause::Sleep
        } else if self.open_away {
            SilenceCause::InterfaceAway
        } else if self.open_startup {
            SilenceCause::NotStarted
        } else {
            SilenceCause::Stopped
        };
        let index = SilenceCause::ALL.iter().position(|c| *c == cause);
        if let Some(index) = index {
            ended.silence_frames[index] += self.open_frames;
        }
        ended.open_frames = 0;
        let dropout = (held || !self.open_startup) && self.open_frames >= self.threshold_frames;
        if dropout {
            ended.long_runs += 1;
            ended.long_run_frames += self.open_frames;
        }
        (ended, dropout as u64)
    }

    fn silence_total(&self) -> u64 {
        self.silence_frames.iter().sum()
    }
}

/// What the receiver counted of the packets, from
/// [`paradiso::receiver::ReceiveCounts`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Packets {
    pub lost: u64,
    pub late: u64,
    pub duplicates: u64,
    /// Every kind of sender restart ([`ReceiveCounts::restarts`]).
    pub restarts: u64,
    /// Packets missed while the machine slept ([`ReceiveCounts::slept`]),
    /// and how long they were.
    pub slept: u64,
    pub slept_ns: i64,
    /// Packets missed while the network interface was away
    /// ([`ReceiveCounts::away`]), and how long they were.
    pub away: u64,
    pub away_ns: i64,
    /// Packets missed while the stream was away (sender or network)
    /// ([`ReceiveCounts::sender_away`]), and how long they were.
    pub sender_away: u64,
    pub sender_away_ns: i64,
}

impl Packets {
    /// From the receiver's counts, its packets `packet_ns` long.
    pub fn of(counts: &ReceiveCounts, packet_ns: i64) -> Packets {
        Packets {
            lost: counts.lost,
            late: counts.late,
            duplicates: counts.duplicates,
            restarts: counts.restarts(),
            slept: counts.slept,
            slept_ns: counts.slept as i64 * packet_ns,
            away: counts.away,
            away_ns: counts.away as i64 * packet_ns,
            sender_away: counts.sender_away,
            sender_away_ns: counts.sender_away as i64 * packet_ns,
        }
    }

    fn slept_text(slept: u64, slept_ns: i64) -> String {
        format!("{slept} ({:.1} s)", slept_ns as f64 / 1e9)
    }
}

/// Everything read at one moment. `played` is `None` when nothing is
/// being played (no sound card), so there is nothing to say of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub played: Option<Played>,
    pub packets: Packets,
}

fn ms(frames: u64, rate: u32) -> f64 {
    frames as f64 * 1000.0 / rate.max(1) as f64
}

/// The causes with any silence, each with its length: `packets missing
/// 30.0 ms`.
fn causes(frames: [u64; SilenceCause::ALL.len()], rate: u32) -> Vec<String> {
    SilenceCause::ALL
        .iter()
        .zip(frames)
        .filter(|(_, frames)| *frames > 0)
        .map(|(cause, frames)| format!("{cause} {:.1} ms", ms(frames, rate)))
        .collect()
}

/// Milliseconds, then the causes with any silence: `45.0 ms (packets
/// missing 30.0 ms, packets late 15.0 ms)`.
fn silence_text(frames: [u64; SilenceCause::ALL.len()], rate: u32) -> String {
    let total: u64 = frames.iter().sum();
    match causes(frames, rate) {
        causes if causes.is_empty() => format!("{:.1} ms", ms(total, rate)),
        causes => format!("{:.1} ms ({})", ms(total, rate), causes.join(", ")),
    }
}

fn count_of(n: u64, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// The part added to the end of each interval's status line: what was
/// played and what was counted since `before`, taken `after`. `rate` is
/// the sound card's, which the frames of `played` are at. Starts with
/// ` | `, so that it can be appended to the line.
pub fn interval_text(before: &Totals, after: &Totals, rate: u32) -> String {
    let mut text = String::new();
    if let (Some(before), Some(after)) = (before.played, after.played) {
        let mut silence = after.silence_frames;
        for (now, then) in silence.iter_mut().zip(before.silence_frames) {
            *now = now.saturating_sub(then);
        }
        text += &format!(
            " | played audio {:.1} ms, silence {}",
            ms(after.audio_frames.saturating_sub(before.audio_frames), rate),
            silence_text(silence, rate)
        );
        if after.open_frames > 0 {
            text += &format!(", silence under way {:.1} ms", ms(after.open_frames, rate));
            if after.open_waiting {
                text += &format!(" ({})", SilenceCause::AwaitingDescription);
            } else if after.open_asleep {
                text += &format!(" ({})", SilenceCause::Sleep);
            } else if after.open_away {
                text += &format!(" ({})", SilenceCause::InterfaceAway);
            }
        }
        text += &format!(
            " | dropouts of {:.0} ms or more {} ({:.1} ms)",
            ms(after.threshold_frames, rate),
            after.long_runs.saturating_sub(before.long_runs),
            ms(
                after.long_run_frames.saturating_sub(before.long_run_frames),
                rate
            )
        );
    }
    let (b, a) = (before.packets, after.packets);
    // `lost` can go down (a packet counted lost turns up late), so its
    // change is signed, and the lines add up to the total.
    // Packets missed asleep, said only when some were.
    let slept = match a.slept.saturating_sub(b.slept) {
        0 => String::new(),
        n => format!(
            " slept {}",
            Packets::slept_text(n, a.slept_ns.saturating_sub(b.slept_ns))
        ),
    };
    let away = match a.away.saturating_sub(b.away) {
        0 => String::new(),
        n => format!(
            " missed away {}",
            Packets::slept_text(n, a.away_ns.saturating_sub(b.away_ns))
        ),
    };
    let gone = match a.sender_away.saturating_sub(b.sender_away) {
        0 => String::new(),
        n => format!(
            " missed while the stream was away {}",
            Packets::slept_text(n, a.sender_away_ns.saturating_sub(b.sender_away_ns))
        ),
    };
    text += &format!(
        " | packets lost {} late {} duplicate {}{slept}{away}{gone} | sender restarts {}",
        a.lost as i64 - b.lost as i64,
        a.late.saturating_sub(b.late),
        a.duplicates.saturating_sub(b.duplicates),
        a.restarts.saturating_sub(b.restarts)
    );
    text
}

/// One line for a run of silence that has ended, if it is a dropout (at
/// least `threshold_frames` long, and not the start-up silence): where it
/// began (seconds since `origin_ns`, on the local clock), how long it
/// lasted and why. `None` for any other run.
pub fn dropout_line(
    start_local_ns: Option<i64>,
    frames: u64,
    cause: SilenceCause,
    origin_ns: i64,
    rate: u32,
    threshold_frames: u64,
) -> Option<String> {
    if frames < threshold_frames || cause == SilenceCause::NotStarted {
        return None;
    }
    let start = match start_local_ns {
        Some(ns) => format!("at {:.3} s", (ns - origin_ns) as f64 / 1e9),
        None => "at an unknown time".to_string(),
    };
    Some(format!(
        "Dropout {start}: {:.1} ms of silence, {cause}.",
        ms(frames, rate)
    ))
}

/// [`dropout_line`] for a run read from the log.
pub fn dropout_line_for(
    run: &SilenceRun,
    origin_ns: i64,
    rate: u32,
    threshold_frames: u64,
) -> Option<String> {
    dropout_line(
        run.start_local_ns,
        run.frames,
        run.cause,
        origin_ns,
        rate,
        threshold_frames,
    )
}

/// A line to say that the reader fell behind, if it did: `missed` runs of
/// silence were overwritten in the log before they were read, so they have
/// no line (the counts include them).
pub fn missed_line(missed: u64) -> Option<String> {
    (missed > 0).then(|| {
        format!(
            "{} not listed: the log was overwritten before it was read \
             (the counts above include {}).",
            count_of(missed, "run of silence was", "runs of silence were"),
            if missed == 1 { "it" } else { "them" }
        )
    })
}

/// Reads the log of runs of silence and says each dropout as it is read.
/// Call [`DropoutWatch::drain`] on every pass of the loop: the log holds
/// 64 runs, so it is to be read at least every 250 ms (see
/// [`paradiso::delivery`]).
pub struct DropoutWatch {
    cursor: RunCursor,
    told_missed: u64,
    origin_ns: i64,
    rate: u32,
    threshold_frames: u64,
}

impl DropoutWatch {
    /// Watches `log`, from its first run; dropout times are seconds since
    /// `origin_ns` (on the local clock), lengths are at `rate`.
    pub fn new(log: &Arc<DeliveryLog>, origin_ns: i64, rate: u32) -> DropoutWatch {
        DropoutWatch {
            cursor: log.cursor(),
            told_missed: 0,
            origin_ns,
            rate,
            threshold_frames: log.long_run_threshold(),
        }
    }

    /// Reads the runs that have ended since the last call and gives each
    /// line to `say`, then a line for runs missed, if any. Never waits.
    pub fn drain(&mut self, mut say: impl FnMut(String)) {
        while let Some(run) = self.cursor.next_run() {
            let line = dropout_line_for(&run, self.origin_ns, self.rate, self.threshold_frames);
            if let Some(line) = line {
                say(line);
            }
        }
        if let Some(line) = missed_line(self.cursor.missed() - self.told_missed) {
            say(line);
        }
        self.told_missed = self.cursor.missed();
    }
}

/// A last line for the part of a second since the last status line, so
/// that the lines add up to [`summary_text`]'s totals: the same text as an
/// interval's, after how long it was.
pub fn last_interval_text(before: &Totals, after: &Totals, rate: u32, seconds: f64) -> String {
    format!("Last {seconds:.1} s{}", interval_text(before, after, rate))
}

/// The line printed at exit: the totals since the start, from `Totals`
/// read when it ended. A run of silence still under way is counted as if
/// it ended then (as `stopped`, `not started` if nothing was played, or
/// `waiting for the stream's description` or `the machine slept` if
/// playback was held), and as a dropout if it is one, said so. Packets
/// missed while asleep are said beside the lost ones when there were any.
pub fn summary_text(totals: &Totals, rate: u32) -> String {
    let p = totals.packets;
    let slept = match p.slept {
        0 => String::new(),
        n => format!(", {n} slept ({:.1} s)", p.slept_ns as f64 / 1e9),
    };
    let away = match p.away {
        0 => String::new(),
        n => format!(", {n} missed away ({:.1} s)", p.away_ns as f64 / 1e9),
    };
    let gone = match p.sender_away {
        0 => String::new(),
        n => format!(
            ", {n} missed while the stream was away ({:.1} s)",
            p.sender_away_ns as f64 / 1e9
        ),
    };
    let packets = format!(
        "packets {} lost, {} late, {} duplicate{slept}{away}{gone}; sender {}",
        p.lost,
        p.late,
        p.duplicates,
        count_of(p.restarts, "restart", "restarts")
    );
    match totals.played {
        None => format!("Counted: {packets}."),
        Some(played) => {
            let (played, under_way) = played.ended_now();
            let seconds = |frames| ms(frames, rate) / 1000.0;
            let silence = played.silence_total();
            let mut text = format!(
                "Played: {:.1} s of audio and {:.1} s of silence",
                seconds(played.audio_frames),
                seconds(silence)
            );
            if silence > 0 {
                text += &format!(" ({})", causes(played.silence_frames, rate).join(", "));
            }
            text += &format!(
                "; {} of {:.0} ms or more, {:.1} ms in all",
                count_of(played.long_runs, "dropout", "dropouts"),
                ms(played.threshold_frames, rate),
                ms(played.long_run_frames, rate)
            );
            if under_way > 0 {
                text += &format!(" ({under_way} still under way at exit)");
            }
            text + &format!("; {packets}.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 frame is 1 ms.
    const RATE: u32 = 1000;

    fn played(audio: u64, causes: &[(SilenceCause, u64)], long: (u64, u64)) -> Played {
        let mut played = Played {
            audio_frames: audio,
            long_runs: long.0,
            long_run_frames: long.1,
            threshold_frames: 20,
            ..Played::default()
        };
        for (cause, frames) in causes {
            let index = SilenceCause::ALL.iter().position(|c| c == cause).unwrap();
            played.silence_frames[index] = *frames;
        }
        played
    }

    #[test]
    fn a_clean_interval_says_so() {
        let before = Totals {
            played: Some(played(5_000, &[(SilenceCause::NotStarted, 100)], (0, 0))),
            packets: Packets::default(),
        };
        let after = Totals {
            played: Some(played(6_000, &[(SilenceCause::NotStarted, 100)], (0, 0))),
            packets: Packets::default(),
        };
        assert_eq!(
            interval_text(&before, &after, RATE),
            " | played audio 1000.0 ms, silence 0.0 ms | dropouts of 20 ms or more 0 (0.0 ms) \
             | packets lost 0 late 0 duplicate 0 | sender restarts 0"
        );
    }

    #[test]
    fn an_interval_with_loss_splits_the_silence_by_cause() {
        let before = Totals {
            played: Some(played(
                5_000,
                &[(SilenceCause::NotStarted, 100), (SilenceCause::Missing, 40)],
                (1, 40),
            )),
            packets: Packets {
                lost: 3,
                late: 1,
                ..Packets::default()
            },
        };
        let mut after = Totals {
            played: Some(played(
                5_925,
                &[
                    (SilenceCause::NotStarted, 100),
                    (SilenceCause::Missing, 105),
                    (SilenceCause::Late, 10),
                ],
                (2, 105),
            )),
            packets: Packets {
                lost: 5,
                late: 2,
                duplicates: 4,
                restarts: 1,
                ..Packets::default()
            },
        };
        after.played.as_mut().unwrap().open_frames = 7;
        assert_eq!(
            interval_text(&before, &after, RATE),
            " | played audio 925.0 ms, silence 75.0 ms (packets missing 65.0 ms, packets late 10.0 ms), \
             silence under way 7.0 ms | dropouts of 20 ms or more 1 (65.0 ms) \
             | packets lost 2 late 1 duplicate 4 | sender restarts 1"
        );
    }

    #[test]
    fn without_a_sound_card_only_the_packets_are_said() {
        let before = Totals::default();
        let after = Totals {
            played: None,
            packets: Packets {
                lost: 1,
                ..Packets::default()
            },
        };
        assert_eq!(
            interval_text(&before, &after, RATE),
            " | packets lost 1 late 0 duplicate 0 | sender restarts 0"
        );
    }

    #[test]
    fn a_counter_that_went_back_is_not_a_huge_number() {
        // A feed replaced, or a reset: saturate, never wrap.
        let before = Totals {
            played: Some(played(9_000, &[], (3, 90))),
            packets: Packets {
                lost: 9,
                ..Packets::default()
            },
        };
        let after = Totals {
            played: Some(played(1_000, &[], (0, 0))),
            packets: Packets::default(),
        };
        let text = interval_text(&before, &after, RATE);
        assert!(text.contains("played audio 0.0 ms"), "{text}");
        assert!(text.contains("packets lost -9"), "{text}");
    }

    #[test]
    fn lost_going_down_is_signed_and_the_lines_add_up() {
        let at = |lost| Totals {
            played: None,
            packets: Packets {
                lost,
                ..Packets::default()
            },
        };
        // 0 -> 5 -> 3 (two turned up late) -> 4: +5, -2, +1 = 4.
        let lines = [
            interval_text(&at(0), &at(5), RATE),
            interval_text(&at(5), &at(3), RATE),
            interval_text(&at(3), &at(4), RATE),
        ];
        assert!(lines[0].contains("packets lost 5 "));
        assert!(lines[1].contains("packets lost -2 "));
        assert!(lines[2].contains("packets lost 1 "));
        assert!(summary_text(&at(4), RATE).contains("packets 4 lost"));
    }

    #[test]
    fn the_last_partial_interval_has_its_own_line() {
        let before = Totals {
            played: Some(played(5_000, &[], (0, 0))),
            packets: Packets::default(),
        };
        let after = Totals {
            played: Some(played(5_400, &[], (0, 0))),
            packets: Packets::default(),
        };
        assert_eq!(
            last_interval_text(&before, &after, RATE, 0.4),
            "Last 0.4 s | played audio 400.0 ms, silence 0.0 ms | dropouts of 20 ms or more 0 \
             (0.0 ms) | packets lost 0 late 0 duplicate 0 | sender restarts 0"
        );
    }

    /// A sender restarted on a new offset: missing audio, then held while
    /// its description is read again (silence of its own kind, said as it
    /// goes), then played again; or still held at exit.
    #[test]
    fn silence_held_for_the_description_is_its_own_kind_and_adds_up() {
        let before = Totals {
            played: Some(played(5_000, &[(SilenceCause::NotStarted, 100)], (0, 0))),
            packets: Packets::default(),
        };
        let mut during = Totals {
            played: Some(played(
                5_000,
                &[
                    (SilenceCause::NotStarted, 100),
                    (SilenceCause::Missing, 1_200),
                ],
                (1, 1_200),
            )),
            packets: Packets {
                restarts: 1,
                ..Packets::default()
            },
        };
        {
            let held = during.played.as_mut().unwrap();
            held.open_frames = 300;
            held.open_waiting = true;
        }
        assert_eq!(
            interval_text(&before, &during, RATE),
            " | played audio 0.0 ms, silence 1200.0 ms (packets missing 1200.0 ms), \
             silence under way 300.0 ms (waiting for the stream's description) \
             | dropouts of 20 ms or more 1 (1200.0 ms) \
             | packets lost 0 late 0 duplicate 0 | sender restarts 1"
        );
        let text = summary_text(&during, RATE);
        assert_eq!(
            text,
            "Played: 5.0 s of audio and 1.6 s of silence (not started 100.0 ms, \
             packets missing 1200.0 ms, waiting for the stream's description 300.0 ms); \
             2 dropouts of 20 ms or more, 1500.0 ms in all (1 still under way at exit); \
             packets 0 lost, 0 late, 0 duplicate; sender 1 restart."
        );
        // Ended: counted under its cause like any other.
        let after = Totals {
            played: Some(played(
                5_500,
                &[
                    (SilenceCause::NotStarted, 100),
                    (SilenceCause::Missing, 1_200),
                    (SilenceCause::AwaitingDescription, 400),
                ],
                (2, 1_600),
            )),
            packets: during.packets,
        };
        let text = interval_text(&during, &after, RATE);
        assert!(
            text.contains("silence 400.0 ms (waiting for the stream's description 400.0 ms)"),
            "{text}"
        );
    }

    /// The machine slept: the packets it missed are said beside the lost
    /// ones (count and time), in the line and at exit, and its silence
    /// still under way at exit is the sleep's, not "stopped".
    #[test]
    fn a_sleep_is_said_in_the_line_and_the_totals() {
        let before = Totals {
            played: Some(played(5_000, &[], (0, 0))),
            packets: Packets::default(),
        };
        let mut after = Totals {
            played: Some(played(5_000, &[], (0, 0))),
            packets: Packets {
                slept: 1_500,
                slept_ns: 1_500_000_000,
                ..Packets::default()
            },
        };
        {
            let held = after.played.as_mut().unwrap();
            held.open_frames = 900;
            held.open_asleep = true;
        }
        assert_eq!(
            interval_text(&before, &after, RATE),
            " | played audio 0.0 ms, silence 0.0 ms, silence under way 900.0 ms \
             (the machine slept) | dropouts of 20 ms or more 0 (0.0 ms) \
             | packets lost 0 late 0 duplicate 0 slept 1500 (1.5 s) | sender restarts 0"
        );
        assert_eq!(
            summary_text(&after, RATE),
            "Played: 5.0 s of audio and 0.9 s of silence (the machine slept 900.0 ms); \
             1 dropout of 20 ms or more, 900.0 ms in all (1 still under way at exit); \
             packets 0 lost, 0 late, 0 duplicate, 1500 slept (1.5 s); sender 0 restarts."
        );
        // None slept: nothing said of it.
        assert!(!interval_text(&before, &before, RATE).contains("slept"));
        assert!(!summary_text(&before, RATE).contains("slept"));
    }

    #[test]
    fn a_run_under_way_at_exit_is_in_the_summary() {
        // The sender stopped; 10 s later the command ends.
        let mut stopped = played(50_000, &[(SilenceCause::NotStarted, 100)], (0, 0));
        stopped.open_frames = 10_000;
        let totals = Totals {
            played: Some(stopped),
            packets: Packets::default(),
        };
        assert_eq!(
            summary_text(&totals, RATE),
            "Played: 50.0 s of audio and 10.1 s of silence (not started 100.0 ms, \
             stopped 10000.0 ms); 1 dropout of 20 ms or more, 10000.0 ms in all \
             (1 still under way at exit); packets 0 lost, 0 late, 0 duplicate; \
             sender 0 restarts."
        );
        // Short, it is silence but not a dropout.
        let mut short = played(50_000, &[], (0, 0));
        short.open_frames = 5;
        let text = summary_text(
            &Totals {
                played: Some(short),
                packets: Packets::default(),
            },
            RATE,
        );
        assert!(
            text.contains("0 dropouts") && !text.contains("under way"),
            "{text}"
        );
        assert!(text.contains("stopped 5.0 ms"), "{text}");
        // Nothing was ever played: start-up silence, never a dropout.
        let mut startup = played(0, &[], (0, 0));
        startup.open_frames = 3_000;
        startup.open_startup = true;
        let text = summary_text(
            &Totals {
                played: Some(startup),
                packets: Packets::default(),
            },
            RATE,
        );
        assert!(
            text.contains("0 dropouts") && text.contains("not started 3000.0 ms"),
            "{text}"
        );
    }

    /// The interface went away: the packets missed are said beside the
    /// lost ones, and the silence under way by its cause.
    #[test]
    fn an_interface_away_is_said_in_the_line_and_the_totals() {
        let before = Totals {
            played: Some(played(5_000, &[], (0, 0))),
            packets: Packets::default(),
        };
        let mut after = Totals {
            played: Some(played(5_000, &[], (0, 0))),
            packets: Packets {
                away: 3_000,
                away_ns: 3_000_000_000,
                ..Packets::default()
            },
        };
        {
            let held = after.played.as_mut().unwrap();
            held.open_frames = 1_200;
            held.open_away = true;
        }
        assert_eq!(
            interval_text(&before, &after, RATE),
            " | played audio 0.0 ms, silence 0.0 ms, silence under way 1200.0 ms \
             (the network interface was away) | dropouts of 20 ms or more 0 (0.0 ms) \
             | packets lost 0 late 0 duplicate 0 missed away 3000 (3.0 s) | sender restarts 0"
        );
        assert_eq!(
            summary_text(&after, RATE),
            "Played: 5.0 s of audio and 1.2 s of silence (the network interface was away \
             1200.0 ms); 1 dropout of 20 ms or more, 1200.0 ms in all (1 still under way at \
             exit); packets 0 lost, 0 late, 0 duplicate, 3000 missed away (3.0 s); sender 0 \
             restarts."
        );
        assert!(!interval_text(&before, &before, RATE).contains("away"));
    }

    #[test]
    fn a_stream_that_was_away_is_said_apart_from_loss() {
        let before = Totals::default();
        let after = Totals {
            played: None,
            packets: Packets {
                sender_away: 22_500,
                sender_away_ns: 22_500_000_000,
                ..Packets::default()
            },
        };
        let line = interval_text(&before, &after, RATE);
        assert!(
            line.contains(
                "lost 0 late 0 duplicate 0 missed while the stream was away 22500 (22.5 s)"
            ),
            "{line}"
        );
        assert!(summary_text(&after, RATE)
            .contains("0 duplicate, 22500 missed while the stream was away (22.5 s); sender"));
        assert!(!interval_text(&before, &before, RATE).contains("stream was away"));
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn counts_from_the_library_are_read_as_they_are() {
        // Built through the library's public Default and its public fields.
        let mut received = ReceiveCounts::default();
        received.lost = 7;
        received.late = 2;
        received.duplicates = 3;
        received.ssrc_changes = 1;
        received.timestamp_jumps = 1;
        received.slept = 4;
        assert_eq!(
            Packets::of(&received, 1_000_000),
            Packets {
                lost: 7,
                late: 2,
                duplicates: 3,
                restarts: 2,
                slept: 4,
                slept_ns: 4_000_000,
                ..Packets::default()
            }
        );
        let mut delivered = DeliveryCounts::default();
        delivered.audio_frames = 480;
        delivered.long_runs = 2;
        delivered.long_run_frames = 90;
        delivered.long_run_threshold = 960;
        let played = Played::of(&delivered);
        assert_eq!((played.audio_frames, played.long_runs), (480, 2));
        assert_eq!(played.long_run_frames, 90);
        assert_eq!(played.threshold_frames, 960);
        assert_eq!(played.open_frames, 0);
    }

    #[test]
    fn a_dropout_is_a_line_with_its_start_length_and_cause() {
        // Starts 12.5 s after the origin, 45 ms long.
        let line = dropout_line(
            Some(1_000_000_000 + 12_500_000_000),
            45,
            SilenceCause::Missing,
            1_000_000_000,
            RATE,
            20,
        );
        assert_eq!(
            line.as_deref(),
            Some("Dropout at 12.500 s: 45.0 ms of silence, packets missing.")
        );
        let unknown = dropout_line(None, 30, SilenceCause::SenderRestart, 0, RATE, 20);
        assert_eq!(
            unknown.as_deref(),
            Some("Dropout at an unknown time: 30.0 ms of silence, sender restarted.")
        );
    }

    #[test]
    fn short_runs_and_start_up_silence_are_not_dropouts() {
        let line = |frames, cause| dropout_line(Some(0), frames, cause, 0, RATE, 20);
        assert_eq!(line(19, SilenceCause::Missing), None);
        assert!(
            line(20, SilenceCause::Missing).is_some(),
            "at the threshold"
        );
        assert_eq!(line(500, SilenceCause::NotStarted), None);
        assert!(line(500, SilenceCause::Stopped).is_some());
    }

    #[test]
    fn missed_runs_are_counted_in_words() {
        assert_eq!(missed_line(0), None);
        assert_eq!(
            missed_line(1).as_deref(),
            Some(
                "1 run of silence was not listed: the log was overwritten before it was read \
                 (the counts above include it)."
            )
        );
        assert!(missed_line(12)
            .unwrap()
            .starts_with("12 runs of silence were not listed"));
    }

    #[test]
    fn the_summary_gives_the_totals() {
        let totals = Totals {
            played: Some(played(
                58_000,
                &[
                    (SilenceCause::NotStarted, 100),
                    (SilenceCause::Missing, 1_900),
                ],
                (2, 1_850),
            )),
            packets: Packets {
                lost: 9,
                late: 3,
                restarts: 1,
                ..Packets::default()
            },
        };
        assert_eq!(
            summary_text(&totals, RATE),
            "Played: 58.0 s of audio and 2.0 s of silence (not started 100.0 ms, \
             packets missing 1900.0 ms); 2 dropouts of 20 ms or more, 1850.0 ms in all; \
             packets 9 lost, 3 late, 0 duplicate; sender 1 restart."
        );
        let clean = Totals {
            played: Some(played(60_000, &[], (0, 0))),
            packets: Packets::default(),
        };
        assert_eq!(
            summary_text(&clean, RATE),
            "Played: 60.0 s of audio and 0.0 s of silence; 0 dropouts of 20 ms or more, \
             0.0 ms in all; packets 0 lost, 0 late, 0 duplicate; sender 0 restarts."
        );
        let no_card = Totals {
            played: None,
            packets: Packets {
                lost: 1,
                ..Packets::default()
            },
        };
        assert_eq!(
            summary_text(&no_card, RATE),
            "Counted: packets 1 lost, 0 late, 0 duplicate; sender 0 restarts."
        );
    }
}
