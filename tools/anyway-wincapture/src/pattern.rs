// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The stage 2 round trip: a pattern played to the render endpoint that
//! comes back on the capture endpoint, checked frame by frame.
//!
//! Every sample is k / 2^23 for an integer k with |k| <= 2^22, so it is the
//! same in float32 and in 24-bit PCM, and survives either device format
//! unchanged. Channel 0 carries the frame number (mod 2^23), so the checker
//! can find where the pattern is; the other channels carry a hash of the
//! frame number and the channel, always an odd k, so no frame of the
//! pattern is all zeros and a zero frame always means "nothing was there".

pub const SCALE: f32 = 8_388_608.0; // 2^23
/// Channel 0 carries the frame number modulo this.
pub const WRAP: u64 = 1 << 23;
const HALF: i64 = 1 << 22;

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// Sample `channel` of pattern frame `n`.
pub fn sample(n: u64, channel: usize) -> f32 {
    let k = if channel == 0 {
        (n % WRAP) as i64 - HALF
    } else {
        let h = mix(n ^ ((channel as u64) << 48)) % (1 << 21);
        (2 * h as i64 + 1) - (1 << 21)
    };
    k as f32 / SCALE
}

/// The frame number (mod 2^23) that channel 0 carries, if it is a value
/// of the pattern.
pub fn frame_of(s0: f32) -> Option<u64> {
    let k = s0 * SCALE;
    if k.fract() != 0.0 || !(-(HALF as f32)..HALF as f32).contains(&k) {
        return None;
    }
    Some((k as i64 + HALF) as u64)
}

/// A run of all-zero frames after the pattern was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZeroRun {
    pub position: u64,
    pub frames: u64,
}

/// Matching frames in a row before the check counts errors: a render
/// stream's first engine period can be ramped in by the audio engine, so
/// the pattern is only "found" once it has come back intact this long.
pub const SETTLE_FRAMES: u64 = 4_800;

#[derive(Default, Debug)]
pub struct Check {
    /// Frames seen before the pattern settled (not checked).
    pub before_settled: u64,
    run: u64,
    candidate: Option<i64>,
    /// Capture position minus pattern frame, once found.
    pub round_trip: Option<i64>,
    /// Round trips seen after the first (each a change; the first
    /// [`MAX_LISTED`] are kept, all are counted in `round_trip_change_count`).
    pub round_trip_changes: Vec<(u64, i64)>,
    pub round_trip_change_count: u64,
    pub frames: u64,
    pub checked: u64,
    pub leading_zeros: u64,
    pub wrong: u64,
    pub first_wrong: Vec<u64>,
    /// The first [`MAX_LISTED`] zero runs; all are counted in
    /// `zero_run_count`.
    pub zero_runs: Vec<ZeroRun>,
    pub zero_run_count: u64,
    pub gaps: u64,
    /// Runs of consecutive wrong frames, each with what its first and
    /// last frame held (the first [`MAX_WRONG_RUNS`]).
    pub wrong_runs: Vec<WrongRun>,
    next_position: Option<u64>,
    zero_start: Option<u64>,
}

/// Wrong-frame runs kept in detail; later ones are only counted in `wrong`.
pub const MAX_WRONG_RUNS: usize = 16;
/// Zero runs and round-trip changes kept in detail (allocated up front);
/// later ones are only counted.
pub const MAX_LISTED: usize = 256;

/// What a wrong frame held, against the frame expected at the round trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrongFrame {
    pub position: u64,
    /// The pattern frame expected here (capture position minus round trip).
    pub expected: i64,
    /// The pattern frame channel 0 names, nearest `expected` (None when
    /// channel 0 is not a pattern value).
    pub found: Option<i64>,
    /// Channels equal to that frame's samples.
    pub found_channels: usize,
    /// Channels equal to the expected frame's samples.
    pub expected_channels: usize,
    pub zero_channels: usize,
    pub channels: usize,
}

impl WrongFrame {
    /// `found - expected`: how many frames later (positive) or earlier
    /// the data is.
    pub fn offset(&self) -> Option<i64> {
        self.found.map(|m| m - self.expected)
    }

    /// Every channel is the found frame: an intact frame from elsewhere in
    /// the pattern, not damaged data.
    pub fn whole(&self) -> bool {
        self.found.is_some() && self.found_channels == self.channels
    }
}

/// Consecutive wrong frames `[start, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrongRun {
    pub start: u64,
    pub end: u64,
    pub first: WrongFrame,
    pub last: WrongFrame,
    /// Every frame of the run, not only the first and last, was a whole
    /// pattern frame at the first frame's offset.
    pub all_whole: bool,
}

impl WrongRun {
    pub fn frames(&self) -> u64 {
        self.end - self.start
    }

    /// The offset of the run when every frame in it is a whole pattern
    /// frame at that one offset.
    pub fn whole_offset(&self) -> Option<i64> {
        if self.all_whole {
            self.first.offset()
        } else {
            None
        }
    }

    /// One line on what the run is. `buffer` is the capture buffer in
    /// frames (`IAudioClient::GetBufferSize`), when known: a run of whole
    /// frames exactly one buffer later is what a capture client that fell
    /// a buffer behind reads (the device had already written the next lap
    /// into the slots it had not read), not damaged data.
    pub fn summary(&self, buffer: Option<u64>) -> String {
        let (a, b) = (self.first, self.last);
        if let Some(off) = self.whole_offset() {
            format!(
                "whole pattern frames {off:+} frames from the expected ones ({})",
                offset_in_buffers(off, buffer)
            )
        } else {
            let one = |w: WrongFrame| {
                match w.found {
                Some(m) => format!(
                    "ch0 names frame {m} ({:+}), {}/{} channels match it, {}/{} as expected, {}/{} zero",
                    m - w.expected,
                    w.found_channels,
                    w.channels,
                    w.expected_channels,
                    w.channels,
                    w.zero_channels,
                    w.channels
                ),
                None => format!(
                    "ch0 not a pattern value, {}/{} channels as expected, {}/{} zero",
                    w.expected_channels, w.channels, w.zero_channels, w.channels
                ),
            }
            };
            format!(
                "damaged or mixed frames; first: {}; last: {}",
                one(a),
                one(b)
            )
        }
    }
}

/// `offset` frames in capture buffers of `buffer` frames, in words.
pub fn offset_in_buffers(offset: i64, buffer: Option<u64>) -> String {
    let Some(size) = buffer.filter(|&b| b > 0).map(|b| b as i64) else {
        return "capture buffer size unknown".into();
    };
    if offset != 0 && offset % size == 0 {
        let k = offset / size;
        let dir = if k > 0 { "later" } else { "earlier" };
        match k.abs() {
            1 => format!("exactly one buffer ({size} frames) {dir}"),
            n => format!("exactly {n} buffers ({size} frames each) {dir}"),
        }
    } else {
        format!("not a whole number of {size}-frame buffers")
    }
}

impl Check {
    /// A check with its lists allocated up front, so that a real-time
    /// capture thread does not allocate for the first few entries.
    pub fn new() -> Check {
        Check {
            first_wrong: Vec::with_capacity(16),
            wrong_runs: Vec::with_capacity(MAX_WRONG_RUNS),
            zero_runs: Vec::with_capacity(MAX_LISTED),
            round_trip_changes: Vec::with_capacity(MAX_LISTED),
            ..Check::default()
        }
    }

    /// One captured frame at device position `position`.
    pub fn frame(&mut self, position: u64, samples: &[f32]) {
        self.frames += 1;
        if let Some(next) = self.next_position {
            if next != position {
                self.gaps += 1;
            }
        }
        self.next_position = Some(position + 1);

        let zero = samples.iter().all(|&s| s == 0.0);
        let Some(rt) = self.round_trip else {
            self.before_settled += 1;
            if zero {
                self.leading_zeros += 1;
                self.run = 0;
                return;
            }
            let found = self
                .find(position, samples)
                .map(|n| position as i64 - n as i64);
            match (found, self.candidate) {
                (Some(r), Some(c)) if r == c => self.run += 1,
                (Some(r), _) => {
                    self.candidate = Some(r);
                    self.run = 1;
                }
                (None, _) => self.run = 0,
            }
            if self.run >= SETTLE_FRAMES {
                self.round_trip = self.candidate;
            }
            return;
        };
        if zero {
            self.zero_start.get_or_insert(position);
            return;
        }
        if let Some(start) = self.zero_start.take() {
            self.push_zero_run(start, position - start);
        }
        let n = position as i64 - rt;
        if n >= 0 && Self::matches(n as u64, samples) {
            self.checked += 1;
            return;
        }
        self.mark_wrong(position);
        self.note_wrong(position, n, samples);
        // The pattern elsewhere: the round trip changed.
        if let Some(m) = self.find(position, samples) {
            let rt2 = position as i64 - m as i64;
            self.round_trip = Some(rt2);
            self.round_trip_change_count += 1;
            if self.round_trip_changes.len() < MAX_LISTED {
                self.round_trip_changes.push((position, rt2));
            }
        }
    }

    /// Closes a zero run still open at the end.
    pub fn finish(&mut self) {
        if let (Some(start), Some(next)) = (self.zero_start.take(), self.next_position) {
            self.push_zero_run(start, next - start);
        }
    }

    fn push_zero_run(&mut self, position: u64, frames: u64) {
        self.zero_run_count += 1;
        if self.zero_runs.len() < MAX_LISTED {
            self.zero_runs.push(ZeroRun { position, frames });
        }
    }

    /// Extends the current wrong run, or starts one.
    fn note_wrong(&mut self, position: u64, expected: i64, samples: &[f32]) {
        let what = Self::describe(position, expected, samples);
        let room = self.wrong_runs.len() < MAX_WRONG_RUNS;
        match self.wrong_runs.last_mut() {
            Some(run) if run.end == position => {
                run.end = position + 1;
                run.last = what;
                run.all_whole &= what.whole() && what.offset() == run.first.offset();
            }
            _ if room => self.wrong_runs.push(WrongRun {
                start: position,
                end: position + 1,
                first: what,
                last: what,
                all_whole: what.whole(),
            }),
            _ => {}
        }
    }

    /// What a wrong frame at `position` holds, against pattern frame
    /// `expected`.
    pub fn describe(position: u64, expected: i64, samples: &[f32]) -> WrongFrame {
        let channels = samples.len();
        let equal_to = |m: i64| {
            if m < 0 {
                return 0;
            }
            (0..channels)
                .filter(|&c| samples[c].to_bits() == sample(m as u64, c).to_bits())
                .count()
        };
        let found = samples.first().and_then(|&s| frame_of(s)).map(|low| {
            // The frame with channel 0 == low nearest the expected one.
            let w = WRAP as i64;
            let mut m = expected - (expected - low as i64).rem_euclid(w);
            if expected - m > w / 2 {
                m += w;
            }
            m
        });
        WrongFrame {
            position,
            expected,
            found,
            found_channels: found.map_or(0, equal_to),
            expected_channels: equal_to(expected),
            zero_channels: samples.iter().filter(|&&s| s == 0.0).count(),
            channels,
        }
    }

    fn mark_wrong(&mut self, position: u64) {
        self.wrong += 1;
        if self.first_wrong.len() < 16 {
            self.first_wrong.push(position);
        }
    }

    fn matches(n: u64, samples: &[f32]) -> bool {
        samples
            .iter()
            .enumerate()
            .all(|(c, &s)| s.to_bits() == sample(n, c).to_bits())
    }

    /// The pattern frame these samples are, taking the frame number from
    /// channel 0 and the 2^23 wrap from the capture position (the pattern
    /// starts no later than the capture).
    fn find(&self, position: u64, samples: &[f32]) -> Option<u64> {
        let low = frame_of(*samples.first()?)?;
        // The largest n <= position with n % WRAP == low.
        let r = position % WRAP;
        let n = if r >= low {
            position - (r - low)
        } else {
            position.checked_sub(r + WRAP - low)?
        };
        Self::matches(n, samples).then_some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u64, channels: usize) -> Vec<f32> {
        (0..channels).map(|c| sample(n, c)).collect()
    }

    #[test]
    fn samples_are_exact_in_24_bits_and_never_all_zero() {
        for n in (0..3_000_000u64).step_by(997) {
            for c in 0..8 {
                let s = sample(n, c);
                let k = s * SCALE;
                assert_eq!(k.fract(), 0.0);
                assert!(k.abs() <= HALF as f32);
                // 24-bit PCM and back.
                let pcm = (s as f64 * 8_388_608.0).round() as i32;
                assert_eq!(pcm as f32 / SCALE, s);
            }
            assert!(frame(n, 2).iter().any(|&s| s != 0.0));
            assert_eq!(frame_of(sample(n, 0)), Some(n % WRAP));
        }
    }

    #[test]
    fn a_clean_round_trip_passes() {
        let mut c = Check::default();
        for p in 0..1000u64 {
            c.frame(p, &[0.0, 0.0]);
        }
        // A ramped-in first engine period, then the pattern.
        for p in 1000..1480u64 {
            let s: Vec<f32> = frame(p - 777, 2).iter().map(|x| x * 0.5).collect();
            c.frame(p, &s);
        }
        for p in 1480..100_000u64 {
            c.frame(p, &frame(p - 777, 2));
        }
        c.finish();
        assert_eq!(c.round_trip, Some(777));
        assert_eq!(c.leading_zeros, 1000);
        assert_eq!((c.wrong, c.gaps), (0, 0));
        assert!(c.zero_runs.is_empty() && c.round_trip_changes.is_empty());
        assert_eq!(c.before_settled, 1000 + 480 + SETTLE_FRAMES);
        assert_eq!(c.checked, 100_000 - c.before_settled);
    }

    #[test]
    fn owner_killed_is_a_zero_run_then_the_same_round_trip() {
        let mut c = Check::default();
        for p in 10..20_000u64 {
            let s = if (12_000..12_600).contains(&p) {
                vec![0.0; 2]
            } else {
                frame(p - 10, 2)
            };
            c.frame(p, &s);
        }
        c.finish();
        assert_eq!(c.wrong, 0);
        assert_eq!(
            c.zero_runs,
            vec![ZeroRun {
                position: 12_000,
                frames: 600
            }]
        );
        assert!(c.round_trip_changes.is_empty());
    }

    #[test]
    fn a_repeated_or_wrong_frame_is_caught() {
        let mut c = Check::default();
        let b = 10_000u64;
        for p in 0..b {
            c.frame(p, &frame(p, 2));
        }
        c.frame(b, &frame(b - 1, 2)); // repeated
        let mut bad = frame(b + 1, 2);
        bad[1] = 0.5;
        c.frame(b + 1, &bad);
        for p in b + 2..b + 200 {
            c.frame(p, &frame(p, 2));
        }
        // b re-locks at round trip 1 (a change), b+1 is wrong, and b+2
        // is wrong against round trip 1 and re-locks at 0 (a change).
        assert_eq!(c.wrong, 3);
        assert_eq!(c.first_wrong, vec![b, b + 1, b + 2]);
        assert_eq!(c.round_trip_changes, vec![(b, 1), (b + 2, 0)]);
        assert_eq!(c.round_trip, Some(0));
    }

    #[test]
    fn wrap_of_the_frame_number_is_found() {
        let mut c = Check::default();
        let rt = 4800u64;
        for p in (WRAP + 5_000)..(WRAP + 16_000) {
            c.frame(p, &frame(p - rt, 4));
        }
        assert_eq!(c.round_trip, Some(rt as i64));
        assert_eq!(c.wrong, 0);
    }

    /// A capture client that fell one buffer behind: WASAPI resumes one
    /// buffer behind the device, and the slots it reads first already hold
    /// the next lap, whole frames exactly one buffer later.
    #[test]
    fn a_lapped_buffer_is_a_run_of_whole_frames_one_buffer_later() {
        let (rt, buffer) = (3119u64, 10_240u64);
        let mut c = Check::new();
        for p in rt..rt + 20_000 {
            c.frame(p, &frame(p - rt, 2));
        }
        // The jump: the next packet is far ahead; its first 1,008 frames
        // are from one buffer later.
        let resume = rt + 20_000 + 23_631;
        for p in resume..resume + 1_008 {
            c.frame(p, &frame(p - rt + buffer, 2));
        }
        for p in resume + 1_008..resume + 5_000 {
            c.frame(p, &frame(p - rt, 2));
        }
        assert_eq!(c.gaps, 1);
        assert_eq!(c.wrong, 1_008);
        assert!(c.round_trip_changes.is_empty());
        assert_eq!(c.wrong_runs.len(), 1);
        let run = c.wrong_runs[0];
        assert_eq!((run.start, run.frames()), (resume, 1_008));
        assert_eq!(run.first.offset(), Some(buffer as i64));
        assert!(run.first.whole() && run.last.whole());
        assert_eq!(run.first.expected_channels, 0);
        assert_eq!(
            run.summary(Some(buffer)),
            "whole pattern frames +10240 frames from the expected ones (exactly one buffer (10240 frames) later)"
        );
        assert!(run
            .summary(Some(9_600))
            .ends_with("(not a whole number of 9600-frame buffers)"));
    }

    #[test]
    fn damaged_frames_are_described_as_such() {
        let mut c = Check::new();
        for p in 0..10_000u64 {
            c.frame(p, &frame(p, 4));
        }
        let mut bad = frame(10_000, 4);
        bad[2] = 0.0;
        c.frame(10_000, &bad);
        c.frame(10_001, &[0.3, 0.0, 0.0, 0.0]);
        for p in 10_002..10_100u64 {
            c.frame(p, &frame(p, 4));
        }
        assert_eq!(c.wrong, 2);
        let run = c.wrong_runs[0];
        assert_eq!((run.start, run.end), (10_000, 10_002));
        assert_eq!(run.first.found, Some(10_000));
        assert_eq!((run.first.found_channels, run.first.zero_channels), (3, 1));
        assert_eq!(run.last.found, None);
        assert!(run.summary(None).starts_with(
            "damaged or mixed frames; first: ch0 names frame 10000 (+0), 3/4 channels match it"
        ));
    }

    #[test]
    fn wrong_runs_are_capped() {
        let mut c = Check::new();
        for p in 0..10_000u64 {
            c.frame(p, &frame(p, 2));
        }
        let mut p = 10_000u64;
        for _ in 0..(MAX_WRONG_RUNS + 5) {
            let mut bad = frame(p, 2);
            bad[1] = 0.5;
            c.frame(p, &bad);
            c.frame(p + 1, &frame(p + 1, 2));
            p += 2;
        }
        assert_eq!(c.wrong, (MAX_WRONG_RUNS + 5) as u64);
        assert_eq!(c.wrong_runs.len(), MAX_WRONG_RUNS);
    }

    /// A run whose ends are whole frames one buffer later but whose middle
    /// is damaged is not "whole".
    #[test]
    fn a_run_is_whole_only_if_every_frame_is() {
        let (buffer, mut c) = (9_600u64, Check::new());
        for p in 0..10_000u64 {
            c.frame(p, &frame(p, 2));
        }
        for p in 10_000..10_100u64 {
            let mut f = frame(p + buffer, 2);
            if p == 10_050 {
                f[1] = 0.5;
            }
            c.frame(p, &f);
        }
        for p in 10_100..10_200u64 {
            c.frame(p, &frame(p, 2));
        }
        let run = c.wrong_runs[0];
        assert_eq!(run.frames(), 100);
        assert!(run.first.whole() && run.last.whole());
        assert_eq!(run.first.offset(), run.last.offset());
        assert!(!run.all_whole);
        assert_eq!(run.whole_offset(), None);
        assert!(run.summary(Some(buffer)).starts_with("damaged or mixed"));
    }

    #[test]
    fn zero_runs_and_round_trip_changes_are_bounded_but_counted() {
        let mut c = Check::new();
        let mut p = 0u64;
        for _ in 0..(MAX_LISTED + 10) {
            for q in p..p + 5_000 {
                c.frame(q, &frame(q, 2));
            }
            c.frame(p + 5_000, &[0.0, 0.0]);
            p += 5_001;
        }
        c.finish();
        assert_eq!(c.zero_run_count, (MAX_LISTED + 10) as u64);
        assert_eq!(c.zero_runs.len(), MAX_LISTED);
        assert_eq!(c.zero_runs.capacity(), MAX_LISTED);
    }

    #[test]
    fn offsets_in_buffers() {
        assert_eq!(
            offset_in_buffers(-9_600, Some(9_600)),
            "exactly one buffer (9600 frames) earlier"
        );
        assert_eq!(
            offset_in_buffers(19_200, Some(9_600)),
            "exactly 2 buffers (9600 frames each) later"
        );
        assert_eq!(
            offset_in_buffers(5, Some(9_600)),
            "not a whole number of 9600-frame buffers"
        );
        assert_eq!(offset_in_buffers(5, None), "capture buffer size unknown");
    }

    #[test]
    fn gaps_are_counted() {
        let mut c = Check::default();
        c.frame(0, &frame(0, 2));
        c.frame(2, &frame(2, 2));
        assert_eq!(c.gaps, 1);
    }
}
