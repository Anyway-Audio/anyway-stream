// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The measurement, kept free of Windows APIs so it is tested everywhere.
//!
//! The capture loop feeds every WASAPI packet in: its device position (frames
//! from the start of the stream), its QPC time stamp (100 ns units, as
//! `IAudioCaptureClient::GetBuffer` reports it), its buffer flags and the
//! samples of the two channels. From those the analyser derives:
//!
//! - **Rate against QPC**: the least-squares slope of device position over
//!   QPC time, in frames per second, and its error from the nominal rate in
//!   ppm. Paradiso's card clock is QPC at 48 000 frames/s, so this should be
//!   0 ppm up to time-stamp jitter.
//! - **Tone frequency against QPC**: cycles per frame (from interpolated
//!   rising zero crossings of channel 1) times the measured rate.
//! - **Discontinuities**, three ways: WASAPI's `DATA_DISCONTINUITY` flag;
//!   device-position gaps (a packet that does not start where the previous
//!   one ended); and sample-level breaks of the sine. A pure tone of angular
//!   frequency w obeys x[n] = 2 cos(w) x[n-1] - x[n-2] exactly, whatever its
//!   amplitude and phase, so any sample whose residual exceeds a tolerance
//!   (relative to the tone's peak) marks a break. A run of such samples
//!   counts as one break.

/// WASAPI's `AUDCLNT_BUFFERFLAGS_*` bits (`_AUDCLNT_BUFFERFLAGS`).
pub const FLAG_DATA_DISCONTINUITY: u32 = 0x1;
pub const FLAG_SILENT: u32 = 0x2;
pub const FLAG_TIMESTAMP_ERROR: u32 = 0x4;

/// Settings for one measurement.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// The stream's sample rate as WASAPI reports it (frames per second).
    pub rate_hz: f64,
    /// The tone the capture should carry.
    pub tone_hz: f64,
    /// A sample breaks the sine when |residual| > tolerance * peak.
    pub tolerance: f64,
}

/// What the analyser found. Every count is over the whole capture.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub packets: u64,
    pub frames: u64,
    /// Seconds of QPC time between the first and the last packet.
    pub qpc_seconds: f64,
    /// Least-squares frames per QPC second (None with fewer than 2 packets).
    pub measured_rate_hz: Option<f64>,
    pub rate_error_ppm: Option<f64>,
    /// Tone frequency in Hz, against QPC (None without two crossings).
    pub tone_hz: Option<f64>,
    pub tone_error_ppm: Option<f64>,
    /// The tone's peak absolute value on channel 1, as captured.
    pub peak: f64,
    /// `DATA_DISCONTINUITY` on the first packet (reported apart: a capture
    /// that just started has no earlier data to be continuous with).
    pub first_packet_discontinuity: bool,
    /// `DATA_DISCONTINUITY` on any later packet.
    pub flagged_discontinuities: u64,
    pub silent_packets: u64,
    pub timestamp_errors: u64,
    /// Packets that did not start at the previous packet's end.
    pub position_gaps: u64,
    /// Frames missing (or repeated, counted the same) across those gaps.
    pub position_gap_frames: u64,
    /// Runs of samples that break the sine on channel 1.
    pub sample_breaks: u64,
    /// Frames whose channel 2 differs from channel 1 (the card sends the
    /// same tone on both).
    pub channel_mismatches: u64,
}

impl Report {
    /// Gate 1: tone within +/- `max_ppm` of nominal against QPC, and no
    /// discontinuity of any kind after the first packet.
    pub fn passes(&self, nominal_tone_hz: f64, max_ppm: f64) -> bool {
        let tone_ok = matches!(self.tone_hz, Some(f) if ((f - nominal_tone_hz) / nominal_tone_hz * 1e6).abs() <= max_ppm);
        tone_ok
            && self.flagged_discontinuities == 0
            && self.position_gaps == 0
            && self.sample_breaks == 0
            && self.silent_packets == 0
            && self.timestamp_errors == 0
    }
}

/// Feeds packets in, then `finish` gives the report.
pub struct Analyser {
    settings: Settings,
    coefficient: f64,
    report: Report,
    expected_position: Option<u64>,
    // Least-squares sums over (t = QPC seconds since the first packet,
    // p = device position since the first packet).
    first: Option<(u64, u64)>,
    n: f64,
    sum_t: f64,
    sum_p: f64,
    sum_tt: f64,
    sum_tp: f64,
    last_t: f64,
    // Sine continuity on channel 1.
    previous: [Option<f64>; 2],
    in_break: bool,
    // Interpolated rising zero crossings, in frames from the stream start.
    first_crossing: Option<f64>,
    last_crossing: Option<f64>,
    crossings: u64,
    sample_index: u64,
}

impl Analyser {
    pub fn new(settings: Settings) -> Self {
        let w = 2.0 * std::f64::consts::PI * settings.tone_hz / settings.rate_hz;
        Analyser {
            settings,
            coefficient: 2.0 * w.cos(),
            report: Report::default(),
            expected_position: None,
            first: None,
            n: 0.0,
            sum_t: 0.0,
            sum_p: 0.0,
            sum_tt: 0.0,
            sum_tp: 0.0,
            last_t: 0.0,
            previous: [None, None],
            in_break: false,
            first_crossing: None,
            last_crossing: None,
            crossings: 0,
            sample_index: 0,
        }
    }

    /// One WASAPI packet. `left` and `right` hold one sample per frame,
    /// already scaled to [-1, 1].
    pub fn packet(
        &mut self,
        device_position: u64,
        qpc_100ns: u64,
        flags: u32,
        left: &[f64],
        right: &[f64],
    ) {
        let r = &mut self.report;
        if r.packets == 0 {
            r.first_packet_discontinuity = flags & FLAG_DATA_DISCONTINUITY != 0;
        } else if flags & FLAG_DATA_DISCONTINUITY != 0 {
            r.flagged_discontinuities += 1;
        }
        if flags & FLAG_SILENT != 0 {
            r.silent_packets += 1;
        }
        if flags & FLAG_TIMESTAMP_ERROR != 0 {
            r.timestamp_errors += 1;
        }
        if let Some(expected) = self.expected_position {
            if device_position != expected {
                r.position_gaps += 1;
                r.position_gap_frames += device_position.abs_diff(expected);
            }
        }
        self.expected_position = Some(device_position + left.len() as u64);
        r.packets += 1;
        r.frames += left.len() as u64;

        if flags & FLAG_TIMESTAMP_ERROR == 0 {
            let (p0, q0) = *self.first.get_or_insert((device_position, qpc_100ns));
            let t = qpc_100ns.wrapping_sub(q0) as f64 * 1e-7;
            let p = device_position.wrapping_sub(p0) as f64;
            self.n += 1.0;
            self.sum_t += t;
            self.sum_p += p;
            self.sum_tt += t * t;
            self.sum_tp += t * p;
            self.last_t = t;
        }

        // A packet flagged silent carries no data to check (WASAPI: treat
        // the buffer as silence); it is already counted above.
        let silent = flags & FLAG_SILENT != 0;
        for (i, &x) in left.iter().enumerate() {
            if !silent {
                self.sample(x);
                if right.get(i).is_some_and(|&y| y != x) {
                    self.report.channel_mismatches += 1;
                }
            }
            self.sample_index += 1;
        }
    }

    fn sample(&mut self, x: f64) {
        let peak = &mut self.report.peak;
        if x.abs() > *peak {
            *peak = x.abs();
        }
        if let [Some(x1), Some(x2)] = self.previous {
            let residual = x - (self.coefficient * x1 - x2);
            let broken = residual.abs() > self.settings.tolerance * self.report.peak.max(1e-6);
            if broken && !self.in_break {
                self.report.sample_breaks += 1;
            }
            self.in_break = broken;
        }
        if let Some(x1) = self.previous[0] {
            if x1 < 0.0 && x >= 0.0 {
                // Linear interpolation between the two samples.
                let at = self.sample_index as f64 - 1.0 + (-x1) / (x - x1);
                self.first_crossing.get_or_insert(at);
                self.last_crossing = Some(at);
                self.crossings += 1;
            }
        }
        self.previous = [Some(x), self.previous[0]];
    }

    pub fn finish(mut self) -> Report {
        let r = &mut self.report;
        r.qpc_seconds = self.last_t;
        let denominator = self.n * self.sum_tt - self.sum_t * self.sum_t;
        if self.n >= 2.0 && denominator > 0.0 {
            let slope = (self.n * self.sum_tp - self.sum_t * self.sum_p) / denominator;
            r.measured_rate_hz = Some(slope);
            r.rate_error_ppm = Some((slope - self.settings.rate_hz) / self.settings.rate_hz * 1e6);
        }
        if let (Some(first), Some(last)) = (self.first_crossing, self.last_crossing) {
            if self.crossings >= 2 && last > first {
                let cycles_per_frame = (self.crossings - 1) as f64 / (last - first);
                let rate = r.measured_rate_hz.unwrap_or(self.settings.rate_hz);
                let tone = cycles_per_frame * rate;
                r.tone_hz = Some(tone);
                r.tone_error_ppm =
                    Some((tone - self.settings.tone_hz) / self.settings.tone_hz * 1e6);
            }
        }
        self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    fn settings() -> Settings {
        Settings {
            rate_hz: RATE,
            tone_hz: 1000.0,
            tolerance: 1e-3,
        }
    }

    /// Frames `start..start+len` of a tone, amplitude 0.5.
    fn tone(start: u64, len: usize, hz: f64) -> Vec<f64> {
        (0..len)
            .map(|i| {
                0.5 * (2.0 * std::f64::consts::PI * hz * (start + i as u64) as f64 / RATE).sin()
            })
            .collect()
    }

    /// Feeds `seconds` of 10 ms packets, the QPC stamp derived from `rate`.
    fn run(analyser: &mut Analyser, seconds: u64, rate: f64, hz: f64) {
        let packet = 480usize;
        let mut position = 0u64;
        while position < seconds * RATE as u64 {
            let samples = tone(position, packet, hz);
            let qpc = (position as f64 / rate * 1e7).round() as u64 + 1_000_000;
            analyser.packet(position, qpc, 0, &samples, &samples);
            position += packet as u64;
        }
    }

    #[test]
    fn clean_tone_passes() {
        let mut a = Analyser::new(settings());
        run(&mut a, 10, RATE, 1000.0);
        let r = a.finish();
        assert_eq!(r.sample_breaks, 0);
        assert_eq!(r.position_gaps, 0);
        assert!(r.rate_error_ppm.unwrap().abs() < 1.0, "{r:?}");
        assert!(r.tone_error_ppm.unwrap().abs() < 1.0, "{r:?}");
        assert!((r.peak - 0.5).abs() < 1e-3);
        assert!(r.passes(1000.0, 100.0));
    }

    #[test]
    fn fast_clock_shows_in_rate_and_tone() {
        // Frames arrive 200 ppm fast against QPC: the tone is 200 ppm high.
        let mut a = Analyser::new(settings());
        run(&mut a, 10, RATE * 1.0002, 1000.0);
        let r = a.finish();
        assert!((r.rate_error_ppm.unwrap() - 200.0).abs() < 1.0, "{r:?}");
        assert!((r.tone_error_ppm.unwrap() - 200.0).abs() < 1.0, "{r:?}");
        assert!(!r.passes(1000.0, 100.0));
    }

    #[test]
    fn dropped_packet_is_a_gap_and_a_break() {
        let mut a = Analyser::new(settings());
        let packet = 480usize;
        for k in 0..100u64 {
            if k == 50 {
                continue; // 10 ms of audio lost
            }
            let position = k * packet as u64;
            let samples = tone(position, packet, 1000.0);
            // A lost packet whose device position is still reported right:
            // the gap shows in the position, and the sine breaks unless the
            // loss is a whole number of periods (480 frames is 10 periods,
            // so shift the next one by a few frames to make it visible).
            let shifted = if k > 50 {
                tone(position + 7, packet, 1000.0)
            } else {
                samples
            };
            a.packet(position, position * 10_000 / 48, 0, &shifted, &shifted);
        }
        let r = a.finish();
        assert_eq!(r.position_gaps, 1);
        assert_eq!(r.position_gap_frames, 480);
        assert_eq!(r.sample_breaks, 1);
        assert!(!r.passes(1000.0, 100.0));
    }

    #[test]
    fn flags_are_counted() {
        let mut a = Analyser::new(settings());
        let s = tone(0, 480, 1000.0);
        a.packet(0, 0, FLAG_DATA_DISCONTINUITY, &s, &s);
        let s = tone(480, 480, 1000.0);
        a.packet(480, 100_000, 0, &s, &s);
        let s = tone(960, 480, 1000.0);
        a.packet(960, 200_000, FLAG_DATA_DISCONTINUITY, &s, &s);
        let r = a.finish();
        assert!(r.first_packet_discontinuity);
        assert_eq!(r.flagged_discontinuities, 1);
    }

    #[test]
    fn channel_mismatch_is_counted() {
        let mut a = Analyser::new(settings());
        let l = tone(0, 480, 1000.0);
        let mut rr = l.clone();
        rr[10] = 0.0;
        a.packet(0, 0, 0, &l, &rr);
        assert_eq!(a.finish().channel_mismatches, 1);
    }

    #[test]
    fn quantised_pcm16_tone_does_not_break() {
        // 16-bit rounding is far inside the 1e-3 tolerance.
        let mut a = Analyser::new(settings());
        let s: Vec<f64> = tone(0, 48_000, 1000.0)
            .into_iter()
            .map(|x| (x * 32768.0).round() / 32768.0)
            .collect();
        a.packet(0, 0, 0, &s, &s);
        assert_eq!(a.finish().sample_breaks, 0);
    }
}
