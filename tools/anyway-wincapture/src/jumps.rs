// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Capture position jumps: a packet whose device position
//! (`IAudioCaptureClient::GetBuffer`'s `pu64DevicePosition`) is not where
//! the previous packet ended. Each one is recorded with its size and with
//! the packet's flags, so the report says whether WASAPI also set
//! `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` on it. Learn defines that flag
//! as "The data in the packet is not correlated with the previous packet's
//! device position; this is possibly due to a stream state transition or
//! timing glitch." On the bench a jump after the client fell a buffer
//! behind came with flags 0x0, so the flag alone does not show a jump; the
//! position does.

use super::analysis::FLAG_DATA_DISCONTINUITY;
use super::pattern::WrongRun;

/// Jumps kept in detail (allocated up front); later ones are only counted,
/// and a wrong run that none of the kept ones explains is then not
/// classified.
pub const MAX_JUMPS: usize = 1024;

/// One position jump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jump {
    /// 1 for the first jump of the run.
    pub number: u64,
    /// The packet's QPC time (100 ns units, as GetBuffer gives it).
    pub qpc: u64,
    pub position: u64,
    pub expected: u64,
    /// Frames in the packet.
    pub frames: u64,
    pub flags: u32,
    /// How long the client was away before this packet (100 ns): the
    /// larger of its pass's wake-to-wake gap and the time since the
    /// previous ReleaseBuffer ([`Away`]), so a stall inside a pass counts.
    pub away_100ns: u64,
}

/// What a jump, checked against the time the client was away before it, is
/// consistent with.
#[derive(Clone, Debug, PartialEq)]
pub enum Cause {
    /// The client was away for at least one buffer, and the jump plus one
    /// buffer is that time (WASAPI resumed one buffer behind the device).
    LateClient { gap_ms: f64 },
    /// Not that; the reason.
    Unexplained(String),
}

impl Jump {
    /// Frames skipped (negative: the position went back).
    pub fn delta(&self) -> i64 {
        self.position as i64 - self.expected as i64
    }

    pub fn discontinuity_flag(&self) -> bool {
        self.flags & FLAG_DATA_DISCONTINUITY != 0
    }

    /// Whether this jump is what a late client sees, with a capture
    /// buffer of `buffer` frames at `rate` Hz. A client away for G frames
    /// (G at least one buffer) finds WASAPI resumed one buffer behind the
    /// device, so the position jumps by G - buffer. G is measured wake to
    /// wake, so the match is allowed one packet plus one 10 ms poll.
    pub fn cause(&self, buffer: u64, rate: u32) -> Cause {
        let rate = u64::from(rate.max(1));
        let gap_frames = self.away_100ns * rate / 10_000_000;
        let gap_ms = self.away_100ns as f64 / 1e4;
        let buffer_ms = buffer as f64 * 1e3 / rate as f64;
        if gap_frames < buffer {
            return Cause::Unexplained(format!(
                "no capture stall preceded it: the client was away {gap_ms:.2} ms before it, less than the {buffer_ms:.1} ms buffer"
            ));
        }
        let predicted = (gap_frames - buffer) as i64;
        let tolerance = (self.frames + rate / 100) as i64;
        let d = self.delta();
        if (d - predicted).abs() <= tolerance {
            Cause::LateClient { gap_ms }
        } else {
            Cause::Unexplained(format!(
                "{gap_ms:.2} ms away before it predicts a jump of {predicted:+} frames (gap minus one {buffer}-frame buffer, within {tolerance}), not {d:+}"
            ))
        }
    }

    /// One line for the log.
    pub fn line(&self, rate: u32) -> String {
        let d = self.delta();
        format!(
            "capture position jump #{} at qpc100ns {}: position {}, expected {} ({d:+} frames, {:+.2} ms), packet {} frames, flags {:#x}, after {:.2} ms away, DATA_DISCONTINUITY {}",
            self.number,
            self.qpc,
            self.position,
            self.expected,
            d as f64 * 1e3 / f64::from(rate.max(1)),
            self.frames,
            self.flags,
            self.away_100ns as f64 / 1e4,
            if self.discontinuity_flag() {
                "set"
            } else {
                "not set"
            }
        )
    }
}

/// How long the capture client was away before each packet, in 100 ns:
/// the larger of the wake-to-wake gap of the pass and the time since the
/// previous ReleaseBuffer. The wake gap alone misses a stall between two
/// GetBuffer calls of one pass (the next packet is then read in the same
/// pass, after a short wake gap).
#[derive(Debug, Default)]
pub struct Away {
    last_wake: Option<u64>,
    last_release: Option<u64>,
    wake_gap: u64,
}

impl Away {
    /// The thread woke for a pass at `now`.
    pub fn wake(&mut self, now: u64) {
        self.wake_gap = self.last_wake.map_or(0, |w| now.saturating_sub(w));
        self.last_wake = Some(now);
    }

    /// Time away before a packet read at `now`.
    pub fn before_packet(&self, now: u64) -> u64 {
        let since_release = self.last_release.map_or(0, |r| now.saturating_sub(r));
        self.wake_gap.max(since_release)
    }

    /// A packet was released at `now`.
    pub fn released(&mut self, now: u64) {
        self.last_release = Some(now);
    }
}

/// Follows packet positions.
#[derive(Debug)]
pub struct Jumps {
    next: Option<u64>,
    pub packets: u64,
    pub count: u64,
    pub flagged: u64,
    /// DATA_DISCONTINUITY on packets after the first (with or without a
    /// jump).
    pub discontinuity_packets: u64,
    pub first_packet_flags: Option<u32>,
    pub list: Vec<Jump>,
}

impl Default for Jumps {
    fn default() -> Jumps {
        Jumps {
            next: None,
            packets: 0,
            count: 0,
            flagged: 0,
            discontinuity_packets: 0,
            first_packet_flags: None,
            // Allocated up front: `packet` runs on the capture thread.
            list: Vec::with_capacity(MAX_JUMPS),
        }
    }
}

impl Jumps {
    /// One packet, read `away_100ns` after the client last attended to
    /// the stream ([`Away`]); the jump, if its position is not where the
    /// last ended.
    pub fn packet(
        &mut self,
        position: u64,
        frames: u64,
        flags: u32,
        qpc: u64,
        away_100ns: u64,
    ) -> Option<Jump> {
        self.packets += 1;
        if self.first_packet_flags.is_none() {
            self.first_packet_flags = Some(flags);
        } else if flags & FLAG_DATA_DISCONTINUITY != 0 {
            self.discontinuity_packets += 1;
        }
        let expected = self.next.replace(position + frames)?;
        if expected == position {
            return None;
        }
        self.count += 1;
        let jump = Jump {
            number: self.count,
            qpc,
            position,
            expected,
            frames,
            flags,
            away_100ns,
        };
        if jump.discontinuity_flag() {
            self.flagged += 1;
        }
        if self.list.len() < MAX_JUMPS {
            self.list.push(jump);
        }
        Some(jump)
    }

    /// The jump a wrong run at `position` belongs to: the latest jump at
    /// or before it whose packet holds it, or that is less than one
    /// `buffer` before it (the first frames after a jump can still match,
    /// so the wrong ones can begin in a later packet). The flag says
    /// whether it is in the jump's own packet.
    pub fn paired(&self, position: u64, buffer: u64) -> Option<(&Jump, bool)> {
        let j = self.list.iter().rev().find(|j| j.position <= position)?;
        let inside = position < j.position + j.frames.max(1);
        (inside || position < j.position + buffer).then_some((j, inside))
    }

    /// More jumps happened than were kept.
    pub fn full(&self) -> bool {
        self.count > self.list.len() as u64
    }
}

/// The verdict on one wrong run: "consistent with a late client" only when
/// every frame of it is a whole pattern frame exactly one buffer later, it
/// lies in the packet of a position jump, and a capture stall of at least
/// one buffer preceded that jump with jump + buffer = the stall. Anything
/// else is "UNEXPLAINED, possible driver fault" (or not classified when
/// the jump list overflowed).
pub fn verdict(run: &WrongRun, jumps: &Jumps, buffer: u64, rate: u32) -> String {
    let unexplained = |why: String| format!("UNEXPLAINED, possible driver fault: {why}");
    let Some((jump, inside)) = jumps.paired(run.start, buffer) else {
        if jumps.full() {
            return format!(
                "not classified: jump list full ({} kept of {}), the jump before this run may not be listed",
                jumps.list.len(),
                jumps.count
            );
        }
        return unexplained(format!(
            "not within one buffer ({buffer} frames) after a capture position jump"
        ));
    };
    let after = if inside {
        String::new()
    } else {
        format!(
            " (the run starts {} frames after the jump packet)",
            run.start - (jump.position + jump.frames)
        )
    };
    if run.whole_offset() != Some(buffer as i64) {
        return unexplained(format!(
            "after jump #{}{after}, but not every frame is a whole pattern frame exactly one buffer ({buffer} frames) later",
            jump.number
        ));
    }
    match jump.cause(buffer, rate) {
        Cause::LateClient { gap_ms } => format!(
            "consistent with a late client: jump #{} followed {gap_ms:.2} ms away{after}, and jump + one buffer matches it",
            jump.number
        ),
        Cause::Unexplained(why) => unexplained(format!("jump #{}{after}: {why}", jump.number)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_packets_are_no_jump() {
        let mut j = Jumps::default();
        for k in 0..100u64 {
            assert_eq!(j.packet(1_000 + k * 480, 480, 0, k, 100_000), None);
        }
        assert_eq!((j.packets, j.count, j.flagged), (100, 0, 0));
    }

    #[test]
    fn a_jump_is_recorded_with_its_flags() {
        let mut j = Jumps::default();
        j.packet(959_040, 480, FLAG_DATA_DISCONTINUITY, 1, 100_000);
        let jump = j
            .packet(983_151, 480, 0, 27_173_988_323, 7_091_700)
            .expect("a jump");
        assert_eq!(jump.delta(), 23_631);
        assert_eq!(jump.expected, 959_520);
        assert!(!jump.discontinuity_flag());
        assert_eq!(
            jump.line(48_000),
            "capture position jump #1 at qpc100ns 27173988323: position 983151, expected 959520 (+23631 frames, +492.31 ms), packet 480 frames, flags 0x0, after 709.17 ms away, DATA_DISCONTINUITY not set"
        );
        // The first packet's flag is shown apart, not counted.
        assert_eq!(j.first_packet_flags, Some(FLAG_DATA_DISCONTINUITY));
        assert_eq!(j.discontinuity_packets, 0);
        let again = j
            .packet(990_000, 480, FLAG_DATA_DISCONTINUITY, 2, 100_000)
            .unwrap();
        assert!(again
            .line(48_000)
            .ends_with("flags 0x1, after 10.00 ms away, DATA_DISCONTINUITY set"));
        assert_eq!((j.count, j.flagged, j.discontinuity_packets), (2, 1, 1));
        let pair = |p: u64| j.paired(p, 10_240).map(|(x, inside)| (x.number, inside));
        assert_eq!(pair(983_151), Some((1, true)));
        assert_eq!(pair(983_630), Some((1, true)));
        assert_eq!(pair(983_631), Some((1, false)));
        assert_eq!(pair(989_999), Some((1, false)));
        assert_eq!(pair(990_100), Some((2, true)));
        assert_eq!(pair(990_000 + 10_240), None);
        assert_eq!(pair(983_150), None);
    }

    #[test]
    fn jumps_are_capped_but_counted() {
        let mut j = Jumps::default();
        let mut p = 0;
        for _ in 0..(MAX_JUMPS + 10) {
            j.packet(p, 10, 0, 0, 0);
            p += 20;
        }
        assert_eq!(j.count, (MAX_JUMPS + 9) as u64);
        assert_eq!(j.list.len(), MAX_JUMPS);
        assert!(j.full());
    }

    use super::super::pattern::{Check, WrongRun};

    fn frame(n: u64) -> Vec<f32> {
        (0..2)
            .map(|c| super::super::pattern::sample(n, c))
            .collect()
    }

    /// The bench case: 709.17 ms away, 10,240-frame buffer, jump +23,631,
    /// then whole frames one buffer later, starting `skip` frames into the
    /// jump packet.
    fn lapped(gap_100ns: u64, skip: u64) -> (WrongRun, Jumps) {
        let (rt, buffer, resume) = (3_119u64, 10_240u64, 983_151u64);
        let stalled_at = resume - 23_631;
        let mut j = Jumps::default();
        let mut c = Check::new();
        j.packet(stalled_at - 480, 480, 0, 1, 100_000);
        for p in stalled_at - 20_000..stalled_at {
            c.frame(p, &frame(p - rt));
        }
        j.packet(resume, 480, 0, 2, gap_100ns).expect("the jump");
        for p in resume..resume + skip {
            c.frame(p, &frame(p - rt));
        }
        for p in resume + skip..resume + 1_008 {
            c.frame(p, &frame(p - rt + buffer));
        }
        for p in resume + 1_008..resume + 2_000 {
            c.frame(p, &frame(p - rt));
        }
        assert_eq!(c.wrong_runs.len(), 1, "{:?}", c.wrong_runs);
        (c.wrong_runs[0], j)
    }

    #[test]
    fn a_stall_then_a_lapped_buffer_is_a_late_client() {
        let (run, j) = lapped(7_091_700, 0);
        let v = verdict(&run, &j, 10_240, 48_000);
        assert!(
            v.starts_with("consistent with a late client: jump #1 followed 709.17 ms away"),
            "{v}"
        );
    }

    /// A stall between two GetBuffer calls of one pass: the wake gap is
    /// 10 ms, but 709 ms passed since the previous ReleaseBuffer.
    #[test]
    fn a_stall_inside_a_pass_counts_as_time_away() {
        let mut a = Away::default();
        a.wake(0);
        a.wake(100_000); // 10 ms later
        assert_eq!(a.before_packet(100_100), 100_000);
        a.released(100_500);
        // The packet closure stalls; the next packet of the same pass.
        let away = a.before_packet(100_500 + 7_091_700);
        assert_eq!(away, 7_091_700);
        a.released(7_192_300);
        // The next pass, after a normal sleep: back to the wake gap.
        a.wake(7_292_300);
        assert_eq!(a.before_packet(7_292_400), 7_192_300);
        // With that time away, the bench jump is a late client.
        let mut j = Jumps::default();
        j.packet(959_040, 480, 0, 1, 100_000);
        let jump = j.packet(983_151, 480, 0, 2, away).unwrap();
        assert_eq!(
            jump.cause(10_240, 48_000),
            Cause::LateClient { gap_ms: 709.17 }
        );
    }

    /// The jump packet's first 600 frames happened to match: the wrong
    /// run starts in the next packet and is still paired with the jump.
    #[test]
    fn a_run_starting_after_the_jump_packet_is_paired_within_a_buffer() {
        let (run, j) = lapped(7_091_700, 600);
        let v = verdict(&run, &j, 10_240, 48_000);
        assert!(
            v.starts_with("consistent with a late client: jump #1 followed 709.17 ms away (the run starts 120 frames after the jump packet)"),
            "{v}"
        );
    }

    #[test]
    fn a_run_starting_inside_the_jump_packet_is_paired_with_it() {
        let (run, j) = lapped(7_091_700, 37);
        assert_eq!(run.start, 983_151 + 37);
        assert!(verdict(&run, &j, 10_240, 48_000).starts_with("consistent with a late client"));
    }

    /// The same data signature with no stall before the jump (a driver
    /// that moved its position by a buffer) is not explained away.
    #[test]
    fn the_same_signature_without_a_stall_is_unexplained() {
        let (run, j) = lapped(100_000, 0);
        let v = verdict(&run, &j, 10_240, 48_000);
        assert!(v.starts_with("UNEXPLAINED, possible driver fault: jump #1: no capture stall preceded it: the client was away 10.00 ms before it"), "{v}");
    }

    /// A stall, but one that does not account for the jump's size.
    #[test]
    fn a_stall_of_the_wrong_length_is_unexplained() {
        let (run, j) = lapped(20_000_000, 0);
        let v = verdict(&run, &j, 10_240, 48_000);
        assert!(
            v.contains("UNEXPLAINED") && v.contains("predicts a jump of +85760 frames"),
            "{v}"
        );
    }

    #[test]
    fn a_run_with_no_jump_is_unexplained_or_unclassified_when_the_list_is_full() {
        let (run, _) = lapped(7_091_700, 0);
        let empty = Jumps::default();
        assert_eq!(
            verdict(&run, &empty, 10_240, 48_000),
            "UNEXPLAINED, possible driver fault: not within one buffer (10240 frames) after a capture position jump"
        );
        let mut full = Jumps::default();
        let mut p = 0;
        for _ in 0..(MAX_JUMPS + 2) {
            full.packet(p, 10, 0, 0, 0);
            p += 20;
        }
        assert!(verdict(&run, &full, 10_240, 48_000)
            .starts_with("not classified: jump list full (1024 kept of 1025)"));
    }
}
