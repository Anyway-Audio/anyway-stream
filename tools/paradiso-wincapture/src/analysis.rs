// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The measurement, kept free of Windows APIs so it is tested everywhere.
//!
//! The Paradiso card's stage 1 capture carries a 1 kHz sine on the left
//! channel and a ramp of the card's frame counter on the right: the 24-bit
//! value `(f mod 48000 - 24000) * 174`, so it rises by exactly
//! 174 / 2^23 per frame and falls back once a second.
//!
//! The capture loop feeds every WASAPI packet in: its device position (frames
//! from the start of the stream), its QPC time stamp (100 ns units, as
//! `IAudioCaptureClient::GetBuffer` reports it), its buffer flags and the
//! samples of the two channels. From those the analyser derives:
//!
//! - **Rate against QPC**: the least-squares slope of device position over
//!   QPC time, in frames per second, and its error from nominal in ppm.
//! - **Tone frequency against QPC**: cycles per frame (from interpolated
//!   rising zero crossings of the left channel) times the measured rate.
//! - **Discontinuities**: WASAPI's `DATA_DISCONTINUITY` flag; device-position
//!   gaps between packets; breaks of the sine (a pure tone obeys
//!   `x[n] = 2 cos(w) x[n-1] - x[n-2]` whatever its amplitude and phase); and
//!   breaks of the ramp (every step must be one frame's step, or the once-a-
//!   period fall). The sine cannot show a splice of whole 48-frame periods;
//!   the ramp shows any splice of one frame or more shorter than its period.
//!   A run of bad samples counts as one break.
//!
//! Leading zeros (both channels exactly 0) are skipped, up to a limit, before
//! any check starts: an engine may deliver preroll silence without the
//! SILENT flag.

/// WASAPI's `AUDCLNT_BUFFERFLAGS_*` bits (`_AUDCLNT_BUFFERFLAGS`).
pub const FLAG_DATA_DISCONTINUITY: u32 = 0x1;
pub const FLAG_SILENT: u32 = 0x2;
pub const FLAG_TIMESTAMP_ERROR: u32 = 0x4;

/// The card's ramp: frames per period and the per-frame step in 24-bit units
/// (windows-driver/src/paradiso.h, `PARADISO_RAMP_*`).
pub const RAMP_PERIOD: u32 = 48_000;
pub const RAMP_STEP_24: u32 = 174;
/// One least significant bit of a 24-bit sample, as a fraction of full scale.
pub const LSB_24: f64 = 1.0 / 8_388_608.0;

/// The ramp's step and its nominal peak-to-peak value, in full scale.
pub fn ramp_step() -> f64 {
    f64::from(RAMP_STEP_24) * LSB_24
}
pub fn ramp_peak_to_peak() -> f64 {
    f64::from(RAMP_PERIOD - 1) * ramp_step()
}

/// Settings for one measurement.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// The stream's sample rate as WASAPI reports it (frames per second).
    pub rate_hz: f64,
    /// The tone the left channel should carry.
    pub tone_hz: f64,
    /// A sample breaks the sine when |residual| > tolerance * peak.
    pub tolerance: f64,
    /// A ramp step is wrong when it is off by more than this (full scale).
    pub ramp_tolerance: f64,
    /// At most this many leading all-zero frames are skipped.
    pub max_leading_silence: u64,
}

impl Settings {
    /// 4 LSB of 24 bits: far above 24-bit and float rounding, far below the
    /// 174-LSB step, so a jump of a single frame is seen.
    pub const DEFAULT_RAMP_TOLERANCE: f64 = 4.0 * LSB_24;
}

/// What the analyser found. Every count is over the whole capture.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub packets: u64,
    pub frames: u64,
    /// Leading all-zero frames skipped before the checks started.
    pub leading_silence_frames: u64,
    /// Seconds of QPC time between the first and the last packet.
    pub qpc_seconds: f64,
    /// Least-squares frames per QPC second (None with fewer than 2 packets).
    pub measured_rate_hz: Option<f64>,
    pub rate_error_ppm: Option<f64>,
    /// Tone frequency in Hz, against QPC (None without two crossings).
    pub tone_hz: Option<f64>,
    pub tone_error_ppm: Option<f64>,
    /// The tone's peak absolute value on the left channel.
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
    /// Runs of samples that break the sine on the left channel.
    pub sine_breaks: u64,
    /// Runs of samples whose ramp step on the right channel is wrong.
    pub ramp_breaks: u64,
    /// Ramp falls (one per period when nothing is lost).
    pub ramp_wraps: u64,
    /// Frames of the right channel checked.
    pub ramp_frames: u64,
    /// Lowest and highest ramp values seen (right channel).
    pub ramp_min: f64,
    pub ramp_max: f64,
}

impl Report {
    /// Gate 1: tone within +/- `max_ppm` of nominal against QPC, and no
    /// discontinuity of any kind after the first packet.
    pub fn passes(&self, nominal_tone_hz: f64, max_ppm: f64) -> bool {
        let tone_ok = matches!(self.tone_hz, Some(f) if ((f - nominal_tone_hz) / nominal_tone_hz * 1e6).abs() <= max_ppm);
        tone_ok
            && self.flagged_discontinuities == 0
            && self.position_gaps == 0
            && self.sine_breaks == 0
            && self.ramp_breaks == 0
            && self.silent_packets == 0
            && self.timestamp_errors == 0
    }

    /// The ramp's peak-to-peak value against nominal, in percent (None
    /// before a whole period's worth of frames was seen). Off by more than 1 % means the
    /// signal was scaled: endpoint volume not at 100 %.
    pub fn ramp_level_error_percent(&self) -> Option<f64> {
        if self.ramp_frames < u64::from(RAMP_PERIOD) {
            return None;
        }
        let nominal = ramp_peak_to_peak();
        Some((self.ramp_max - self.ramp_min - nominal) / nominal * 100.0)
    }
}

/// Feeds packets in, then `finish` gives the report.
pub struct Analyser {
    settings: Settings,
    coefficient: f64,
    step: f64,
    wrap_step: f64,
    report: Report,
    expected_position: Option<u64>,
    started: bool,
    // Least-squares sums over (t = QPC seconds since the first packet,
    // p = device position since the first packet).
    first: Option<(u64, u64)>,
    n: f64,
    sum_t: f64,
    sum_p: f64,
    sum_tt: f64,
    sum_tp: f64,
    last_t: f64,
    // The left channel's last two samples, and the right channel's last one.
    previous: [Option<f64>; 2],
    previous_ramp: Option<f64>,
    in_sine_break: bool,
    in_ramp_break: bool,
    // Interpolated rising zero crossings, in frames from the stream start.
    first_crossing: Option<f64>,
    last_crossing: Option<f64>,
    crossings: u64,
    sample_index: u64,
}

impl Analyser {
    pub fn new(settings: Settings) -> Self {
        let w = 2.0 * std::f64::consts::PI * settings.tone_hz / settings.rate_hz;
        let step = ramp_step();
        Analyser {
            settings,
            coefficient: 2.0 * w.cos(),
            step,
            wrap_step: step - f64::from(RAMP_PERIOD) * step,
            report: Report {
                ramp_min: f64::INFINITY,
                ramp_max: f64::NEG_INFINITY,
                ..Report::default()
            },
            expected_position: None,
            started: false,
            first: None,
            n: 0.0,
            sum_t: 0.0,
            sum_p: 0.0,
            sum_tt: 0.0,
            sum_tp: 0.0,
            last_t: 0.0,
            previous: [None, None],
            previous_ramp: None,
            in_sine_break: false,
            in_ramp_break: false,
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

        // A packet flagged silent carries no data to check (it is counted
        // above); the checks restart after it.
        if flags & FLAG_SILENT != 0 {
            self.sample_index += left.len() as u64;
            self.previous = [None, None];
            self.previous_ramp = None;
            return;
        }
        for (i, &x) in left.iter().enumerate() {
            let y = right.get(i).copied().unwrap_or(0.0);
            if !self.started {
                if x == 0.0
                    && y == 0.0
                    && self.report.leading_silence_frames < self.settings.max_leading_silence
                {
                    self.report.leading_silence_frames += 1;
                    self.sample_index += 1;
                    continue;
                }
                self.started = true;
            }
            self.sine_sample(x);
            self.ramp_sample(y);
            self.sample_index += 1;
        }
    }

    fn sine_sample(&mut self, x: f64) {
        if x.abs() > self.report.peak {
            self.report.peak = x.abs();
        }
        if let [Some(x1), Some(x2)] = self.previous {
            let residual = x - (self.coefficient * x1 - x2);
            let broken = residual.abs() > self.settings.tolerance * self.report.peak.max(1e-6);
            if broken && !self.in_sine_break {
                self.report.sine_breaks += 1;
            }
            self.in_sine_break = broken;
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

    fn ramp_sample(&mut self, y: f64) {
        self.report.ramp_frames += 1;
        self.report.ramp_min = self.report.ramp_min.min(y);
        self.report.ramp_max = self.report.ramp_max.max(y);
        if let Some(y1) = self.previous_ramp {
            let d = y - y1;
            let tolerance = self.settings.ramp_tolerance;
            let broken = if (d - self.step).abs() <= tolerance {
                false
            } else if (d - self.wrap_step).abs() <= tolerance {
                self.report.ramp_wraps += 1;
                false
            } else {
                true
            };
            if broken && !self.in_ramp_break {
                self.report.ramp_breaks += 1;
            }
            self.in_ramp_break = broken;
        }
        self.previous_ramp = Some(y);
    }

    pub fn finish(mut self) -> Report {
        let r = &mut self.report;
        if !r.ramp_min.is_finite() {
            r.ramp_min = 0.0;
            r.ramp_max = 0.0;
        }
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
            ramp_tolerance: Settings::DEFAULT_RAMP_TOLERANCE,
            max_leading_silence: 24_000,
        }
    }

    /// The card's left channel at card frame `f`, amplitude 0.5.
    fn sine(f: u64, hz: f64) -> f64 {
        0.5 * (2.0 * std::f64::consts::PI * hz * f as f64 / RATE).sin()
    }

    /// The card's right channel at card frame `f`, as a float stream
    /// (exactly what the driver writes in float, or 24-in-32 scaled).
    fn ramp(f: u64) -> f64 {
        let index = (f % u64::from(RAMP_PERIOD)) as i64 - i64::from(RAMP_PERIOD / 2);
        (index * i64::from(RAMP_STEP_24)) as f64 * LSB_24
    }

    /// Card frames for the given positions, as two channels.
    fn frames(card_frames: impl Iterator<Item = u64>, hz: f64) -> (Vec<f64>, Vec<f64>) {
        card_frames.map(|f| (sine(f, hz), ramp(f))).unzip()
    }

    /// Feeds `seconds` of 10 ms packets, the QPC stamp derived from `rate`.
    fn run(analyser: &mut Analyser, seconds: u64, rate: f64, hz: f64) {
        let packet = 480u64;
        let mut position = 0u64;
        while position < seconds * RATE as u64 {
            let (l, r) = frames(position..position + packet, hz);
            let qpc = (position as f64 / rate * 1e7).round() as u64 + 1_000_000;
            analyser.packet(position, qpc, 0, &l, &r);
            position += packet;
        }
    }

    #[test]
    fn clean_signal_passes() {
        let mut a = Analyser::new(settings());
        run(&mut a, 10, RATE, 1000.0);
        let r = a.finish();
        assert_eq!(r.sine_breaks, 0, "{r:?}");
        assert_eq!(r.ramp_breaks, 0, "{r:?}");
        assert_eq!(r.ramp_wraps, 9, "{r:?}");
        assert_eq!(r.position_gaps, 0);
        assert!(r.rate_error_ppm.unwrap().abs() < 1.0, "{r:?}");
        assert!(r.tone_error_ppm.unwrap().abs() < 1.0, "{r:?}");
        assert!(r.ramp_level_error_percent().unwrap().abs() < 0.01, "{r:?}");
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

    /// Packets of 480 frames whose content skips `skip` card frames after
    /// packet 50 (negative = repeat), with WASAPI positions continuous: the
    /// engine read the wrong data on time, so only the samples show it.
    fn spliced(skip: i64) -> Report {
        let mut a = Analyser::new(settings());
        for k in 0..300u64 {
            let position = k * 480;
            let card = if k > 50 {
                (position as i64 + skip) as u64
            } else {
                position
            };
            let (l, r) = frames(card..card + 480, 1000.0);
            a.packet(position, position * 10_000 / 48, 0, &l, &r);
        }
        a.finish()
    }

    #[test]
    fn dropped_tick_of_48_frames_breaks_the_ramp_only() {
        let r = spliced(48);
        assert_eq!(
            r.sine_breaks, 0,
            "a whole tone period is invisible to the sine"
        );
        assert_eq!(r.ramp_breaks, 1, "{r:?}");
        assert_eq!(r.position_gaps, 0);
        assert!(!r.passes(1000.0, 100.0));
    }

    #[test]
    fn repeated_packet_of_480_frames_breaks_the_ramp_only() {
        let r = spliced(-480);
        assert_eq!(r.sine_breaks, 0);
        assert_eq!(r.ramp_breaks, 1, "{r:?}");
        assert!(!r.passes(1000.0, 100.0));
    }

    #[test]
    fn single_frame_skip_is_seen() {
        let r = spliced(1);
        assert_eq!(r.ramp_breaks, 1, "{r:?}");
        assert_eq!(r.sine_breaks, 1, "{r:?}");
    }

    #[test]
    fn position_gap_is_counted() {
        let mut a = Analyser::new(settings());
        for k in 0..100u64 {
            if k == 50 {
                continue;
            }
            let position = k * 480;
            let (l, r) = frames(position..position + 480, 1000.0);
            a.packet(position, position * 10_000 / 48, 0, &l, &r);
        }
        let r = a.finish();
        assert_eq!(r.position_gaps, 1);
        assert_eq!(r.position_gap_frames, 480);
        assert_eq!(r.ramp_breaks, 1);
    }

    #[test]
    fn leading_zeros_are_skipped() {
        let mut a = Analyser::new(settings());
        let zeros = vec![0.0; 480];
        a.packet(0, 0, 0, &zeros, &zeros);
        // The card's signal starts at some card frame, mid-period.
        for k in 1..100u64 {
            let position = k * 480;
            let card = 12_345 + position;
            let (l, r) = frames(card..card + 480, 1000.0);
            a.packet(position, position * 10_000 / 48, 0, &l, &r);
        }
        let r = a.finish();
        assert_eq!(r.leading_silence_frames, 480);
        assert_eq!(r.sine_breaks, 0, "{r:?}");
        assert_eq!(r.ramp_breaks, 0, "{r:?}");
    }

    #[test]
    fn quantised_24_bit_and_float32_streams_do_not_break() {
        // The engine's float32 carries 24-bit values exactly; check a
        // float32 round trip of both channels as well.
        let mut a = Analyser::new(settings());
        let (l, r): (Vec<f64>, Vec<f64>) = frames(0..96_000, 1000.0);
        let l: Vec<f64> = l.into_iter().map(|x| f64::from(x as f32)).collect();
        let r: Vec<f64> = r.into_iter().map(|x| f64::from(x as f32)).collect();
        a.packet(0, 0, 0, &l, &r);
        let r = a.finish();
        assert_eq!(r.sine_breaks, 0);
        assert_eq!(r.ramp_breaks, 0);
        assert_eq!(r.ramp_wraps, 1);
    }

    #[test]
    fn low_volume_shows_in_the_ramp_level() {
        let mut a = Analyser::new(settings());
        let (l, r) = frames(0..96_000, 1000.0);
        let r: Vec<f64> = r.into_iter().map(|x| x * 0.9).collect();
        a.packet(0, 0, 0, &l, &r);
        let report = a.finish();
        assert!(report.ramp_breaks > 0);
        assert!((report.ramp_level_error_percent().unwrap() + 10.0).abs() < 0.1);
    }

    #[test]
    fn flags_are_counted() {
        let mut a = Analyser::new(settings());
        for (k, flags) in [FLAG_DATA_DISCONTINUITY, 0, FLAG_DATA_DISCONTINUITY]
            .into_iter()
            .enumerate()
        {
            let position = k as u64 * 480;
            let (l, r) = frames(position..position + 480, 1000.0);
            a.packet(position, position * 10_000 / 48, flags, &l, &r);
        }
        let r = a.finish();
        assert!(r.first_packet_discontinuity);
        assert_eq!(r.flagged_discontinuities, 1);
    }
}
