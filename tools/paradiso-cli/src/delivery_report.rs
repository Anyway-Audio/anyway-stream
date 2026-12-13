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

use paradiso::delivery::{DeliveryCounts, SilenceCause, SilenceRun};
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
    /// The silence under way now, if any.
    pub open_frames: u64,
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
            threshold_frames: counts.long_run_threshold,
        }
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
}

impl Packets {
    pub fn of(counts: &ReceiveCounts) -> Packets {
        Packets {
            lost: counts.lost,
            late: counts.late,
            duplicates: counts.duplicates,
            restarts: counts.restarts(),
        }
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
    text += &format!(
        " | packets lost {} late {} duplicate {} | sender restarts {}",
        a.lost.saturating_sub(b.lost),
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

/// The line printed at exit: the totals since the start, from `Totals`
/// read when it ended.
pub fn summary_text(totals: &Totals, rate: u32) -> String {
    let p = totals.packets;
    let packets = format!(
        "packets {} lost, {} late, {} duplicate; sender {}",
        p.lost,
        p.late,
        p.duplicates,
        count_of(p.restarts, "restart", "restarts")
    );
    match totals.played {
        None => format!("Counted: {packets}."),
        Some(played) => {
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
                "; {} of {:.0} ms or more, {:.1} ms in all; {packets}.",
                count_of(played.long_runs, "dropout", "dropouts"),
                ms(played.threshold_frames, rate),
                ms(played.long_run_frames, rate)
            );
            text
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
                duplicates: 0,
                restarts: 0,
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
        assert!(text.contains("packets lost 0"), "{text}");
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
                duplicates: 0,
                restarts: 1,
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
