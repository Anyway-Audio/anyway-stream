// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A PHC disciplined from a GNSS receiver: its pulse per second, stamped
//! by the card's clock on one of its pins (external timestamps), and the
//! second each pulse marks, from the receiver's NMEA sentences. No I/O:
//! [`GnssDiscipline`] takes the external timestamp events, the sentences
//! and the passing of time, and answers with [`Action`]s for the PHC and a
//! [`GnssStatus`].
//!
//! # A pulse and its label
//!
//! The receiver's pulse marks the start of a UTC second; the RMC or ZDA
//! sentence that follows it, within [`GnssConfig::label_window_ns`], names
//! that second (the usual convention, u-blox's among them). The pulse's
//! PHC time less the second (on TAI, plus TAI − UTC) is the offset the
//! servo takes.
//!
//! Once the clock is locked, the PHC's own count of seconds is checked
//! against each label: a label that disagrees is passed over (the count
//! is kept) until [`GnssConfig::label_confirm`] labels in a row agree with
//! each other and not with the count, which is then believed (a step).
//! A pulse with no sentence is labelled from the count, but only while
//! sentences keep coming: with none for [`GnssConfig::sentence_timeout_ns`]
//! (or after one saying the receiver has no fix, until one says it has a
//! fix again) pulses are dropped, as nothing shows they are still
//! traceable. A run of [`GnssConfig::label_confirm`] labels disagreeing by
//! exactly one second, starting at the start of a UTC month whose last day
//! may hold a leap second (the end of June or December), is a leap second
//! the sentences did not mark: TAI − UTC is moved by one, not the clock. A
//! single such label is passed over like any other. A sentence naming
//! second 60 moves TAI − UTC at once.
//!
//! # Pulses
//!
//! [`PulseFilter`] passes on one pulse a second. With
//! [`PulseConfig::width`] set, both edges are stamped and a pulse is a
//! pair of events within the width range, its first edge the one on time
//! (whatever the polarity: the active part of a PPS is shorter than half a
//! second); without it only the configured edge is stamped. Either way, a
//! pulse not a whole number of seconds after the last one passed (within
//! [`PulseConfig::spacing_tolerance_ns`]) is dropped, until three in a row
//! agree with each other, when the filter follows them (the receiver
//! moved its pulse).
//!
//! # Holdover and quality
//!
//! With no pulse for [`GnssConfig::holdover_after_ns`] (or a receiver that
//! says it has no fix, or no sentence for
//! [`GnssConfig::sentence_timeout_ns`]) a locked clock enters holdover: the
//! servo's holdover frequency is set and the clock runs on it. The clock's
//! quality ([`GnssStatus::quality`]) states only what is shown:
//!
//! * locked: clockClass 6; clockAccuracy from the receiver's own stated
//!   accuracy ([`GnssConfig::receiver_accuracy_ns`]) plus the measured
//!   tracking error (|mean| + 3σ of the last offsets), and unknown (0xFE)
//!   when the receiver's figure is not given; offsetScaledLogVariance
//!   from the offsets' variance;
//! * holdover: clockClass 7 while the servo's own bound on the error so
//!   far ([`anyway_ptp_servo::Servo::uncertainty`], 3σ) is within
//!   [`GnssConfig::holdover_limit_ns`] and no longer than
//!   [`GnssConfig::holdover_max_ns`]; clockAccuracy from that bound;
//!   variance unknown. A servo with no bound (PI), or none at all
//!   (observing), states no holdover: the clock goes straight to free
//!   running (still on the servo's holdover frequency, when steering);
//! * anything else: free running (248, unknown, 0xFFFF).

use anyway_ptp_servo::{Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy};

use super::nmea::{ends_june_or_december, NmeaTime};
use super::utc_offset::UtcOffset;
use super::{make_servo, Action, Oscillator, Recent, Timescale};
use crate::proto::ptp::quality::{self, Quality};

const NS: i64 = 1_000_000_000;

/// Which edge of the receiver's pulse is on time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    /// The rising edge (most receivers).
    Rising,
    /// The falling edge (a board whose PPS line is inverted).
    Falling,
}

/// How pulses are filtered.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PulseConfig {
    /// The edge on time; with [`PulseConfig::width`] set, both are stamped
    /// and this says only which one the receiver's pulse starts with.
    pub edge: Edge,
    /// The range of pulse widths accepted, ns (both edges stamped); `None`
    /// to stamp one edge and not check widths.
    pub width: Option<(i64, i64)>,
    /// How far from a whole number of seconds after the last pulse a
    /// pulse may be, ns, plus 100 ppm of the gap for the clock's own
    /// error.
    pub spacing_tolerance_ns: i64,
}

impl Default for PulseConfig {
    fn default() -> Self {
        PulseConfig {
            edge: Edge::Rising,
            width: None,
            spacing_tolerance_ns: 1_000_000,
        }
    }
}

/// What the pulse filter has done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PulseCounts {
    /// Events read.
    pub events: u64,
    /// Pulses passed on.
    pub pulses: u64,
    /// Events dropped for a width outside the range (or an edge without
    /// its partner).
    pub bad_width: u64,
    /// Pulses dropped for being off the one-second spacing.
    pub off_spacing: u64,
    /// Times the filter followed a pulse that moved.
    pub moved: u64,
}

/// One pulse a second out of the external timestamp events.
#[derive(Debug, Clone)]
pub struct PulseFilter {
    cfg: PulseConfig,
    /// A first edge waiting for its second (width filter).
    first_edge: Option<i64>,
    last: Option<i64>,
    /// Pulses off the spacing that agree with each other: the latest and
    /// how many.
    moved: Option<(i64, u32)>,
    counts: PulseCounts,
}

impl PulseFilter {
    /// Off-spacing pulses in a row, agreeing with each other, that the
    /// filter then follows.
    pub const FOLLOW_AFTER: u32 = 3;

    /// A filter.
    pub fn new(cfg: PulseConfig) -> Self {
        PulseFilter {
            cfg,
            first_edge: None,
            last: None,
            moved: None,
            counts: PulseCounts::default(),
        }
    }

    /// Its counts.
    pub fn counts(&self) -> PulseCounts {
        self.counts
    }

    /// Whether `b` is a whole number (one or more) of seconds after `a`.
    fn spaced(&self, a: i64, b: i64) -> bool {
        let gap = b - a;
        let n = (gap + NS / 2).div_euclid(NS);
        if n < 1 {
            return false;
        }
        let off = (gap - n * NS).abs();
        off <= self.cfg.spacing_tolerance_ns + gap / 10_000
    }

    /// One external timestamp event, the PHC's time of it, ns; the
    /// on-time edge of a pulse when it is one.
    pub fn event(&mut self, phc_ns: i64) -> Option<i64> {
        self.counts.events += 1;
        let pulse = match self.cfg.width {
            None => phc_ns,
            Some((min, max)) => match self.first_edge.take() {
                None => {
                    self.first_edge = Some(phc_ns);
                    return None;
                }
                Some(first) => {
                    let width = phc_ns - first;
                    if (min..=max).contains(&width) {
                        first
                    } else if width < min {
                        // A glitch: both edges go.
                        self.counts.bad_width += 2;
                        return None;
                    } else {
                        // The first edge lost its partner; this one may
                        // start the next pulse.
                        self.counts.bad_width += 1;
                        self.first_edge = Some(phc_ns);
                        return None;
                    }
                }
            },
        };
        self.spacing(pulse)
    }

    fn spacing(&mut self, pulse: i64) -> Option<i64> {
        let Some(last) = self.last else {
            self.last = Some(pulse);
            self.counts.pulses += 1;
            return Some(pulse);
        };
        if self.spaced(last, pulse) {
            self.last = Some(pulse);
            self.moved = None;
            self.counts.pulses += 1;
            return Some(pulse);
        }
        self.counts.off_spacing += 1;
        let run = match self.moved {
            Some((prev, run)) if self.spaced(prev, pulse) => run + 1,
            _ => 1,
        };
        if run >= Self::FOLLOW_AFTER {
            self.moved = None;
            self.last = Some(pulse);
            self.counts.moved += 1;
            self.counts.pulses += 1;
            return Some(pulse);
        }
        self.moved = Some((pulse, run));
        None
    }

    /// The PHC was stepped by `by_ns`: times held move with it.
    pub fn shift(&mut self, by_ns: i64) {
        for t in [&mut self.first_edge, &mut self.last].into_iter().flatten() {
            *t += by_ns;
        }
        if let Some((t, _)) = &mut self.moved {
            *t += by_ns;
        }
    }
}

/// How the discipline runs.
#[derive(Debug, Clone)]
pub struct GnssConfig {
    /// The pulse filter.
    pub pulses: PulseConfig,
    /// TAI − UTC, and its source.
    pub utc_offset: UtcOffset,
    /// The timescale the PHC is to keep.
    pub timescale: Timescale,
    /// Steer the PHC (`false`: observe only, as alongside another program
    /// that steers it: measure, label and rate it, ask nothing).
    pub steer: bool,
    /// The servo.
    pub servo: ServoKind,
    /// The card clock's oscillator: the Kalman servo's model, and so the
    /// holdover bound; its [`Oscillator::unmeasured_holdover_max_s`]
    /// caps [`GnssConfig::holdover_max_ns`].
    pub oscillator: Oscillator,
    /// The servo's step thresholds.
    pub steps: StepPolicy,
    /// The longest a sentence may come after the pulse it labels, ns.
    pub label_window_ns: i64,
    /// No sentence at all for this long, ns: pulses are no longer
    /// labelled from the count, and a locked clock enters holdover.
    /// `None`: no sentences are expected (observing with
    /// [`GnssConfig::seconds_from_clock`] and no receiver output).
    pub sentence_timeout_ns: Option<i64>,
    /// Labels in a row that disagree with the clock's count of seconds
    /// before they are believed.
    pub label_confirm: u32,
    /// No pulse for this long, ns: holdover (or, before lock, waiting).
    pub holdover_after_ns: i64,
    /// The longest holdover stated as clockClass 7, ns.
    pub holdover_max_ns: i64,
    /// The largest error bound (3σ) stated as clockClass 7 in holdover,
    /// ns.
    pub holdover_limit_ns: f64,
    /// Locked: the last [`GnssConfig::locked_count`] offsets within this,
    /// ns, and the servo locked.
    pub locked_within_ns: f64,
    /// See [`GnssConfig::locked_within_ns`].
    pub locked_count: usize,
    /// The receiver's own stated accuracy of its pulse against UTC, ns
    /// (its datasheet's figure); `None`: not known, and clockAccuracy is
    /// then stated as unknown.
    pub receiver_accuracy_ns: Option<f64>,
    /// With no sentence to start from, take the second a pulse marks from
    /// the PHC's own time (the nearest whole second). Only for a clock
    /// already within half a second, as one another program steers when
    /// this one observes it without the receiver's sentences.
    pub seconds_from_clock: bool,
}

impl Default for GnssConfig {
    fn default() -> Self {
        GnssConfig {
            pulses: PulseConfig::default(),
            utc_offset: UtcOffset::built_in(),
            timescale: Timescale::Tai,
            steer: true,
            servo: ServoKind::Kalman,
            oscillator: Oscillator::CRYSTAL,
            steps: StepPolicy::default(),
            label_window_ns: 900_000_000,
            sentence_timeout_ns: Some(5 * NS),
            label_confirm: 3,
            holdover_after_ns: 2_500_000_000,
            holdover_max_ns: 4 * 3600 * NS,
            holdover_limit_ns: 1_000.0,
            locked_within_ns: 500.0,
            locked_count: 4,
            receiver_accuracy_ns: None,
            seconds_from_clock: false,
        }
    }
}

/// Where the discipline is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GnssState {
    /// No pulse yet (or none since the last holdover ran out).
    WaitingForPulse,
    /// Pulses, but no second label to start from.
    WaitingForLabel,
    /// Pulses labelled, the servo pulling the clock in.
    Locking,
    /// Locked to the pulses.
    Locked,
    /// Pulses lost (or the receiver lost its fix) after lock: running on
    /// the holdover frequency.
    Holdover,
    /// Holdover ran out: free running.
    FreeRunning,
}

impl GnssState {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            GnssState::WaitingForPulse => "waiting-for-pulse",
            GnssState::WaitingForLabel => "waiting-for-label",
            GnssState::Locking => "locking",
            GnssState::Locked => "locked",
            GnssState::Holdover => "holdover",
            GnssState::FreeRunning => "free-running",
        }
    }
}

/// What labelling has seen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LabelCounts {
    /// Pulses labelled by a sentence that agreed (or started the count).
    pub agreed: u64,
    /// Sentences whose second disagreed with the count and were passed
    /// over.
    pub disagreed: u64,
    /// Times a run of disagreeing labels was believed (a step).
    pub believed: u64,
    /// Pulses with no sentence in their window, labelled from the count.
    pub from_count: u64,
    /// Pulses dropped for want of any label (before the count starts).
    pub unlabelled: u64,
    /// Pulses dropped as not traceable: the receiver said it had no fix,
    /// or no sentence came for [`GnssConfig::sentence_timeout_ns`].
    pub untraceable: u64,
    /// Pulses whose second was taken from the PHC's own time
    /// ([`GnssConfig::seconds_from_clock`]).
    pub from_clock: u64,
    /// Sentences saying the receiver has no fix.
    pub no_fix: u64,
    /// Leap seconds applied to TAI − UTC.
    pub leaps: u64,
}

/// The discipline's state for a status line.
#[derive(Debug, Clone)]
pub struct GnssStatus {
    /// Where it is.
    pub state: GnssState,
    /// The last pulse's offset, PHC − the second it marks, ns.
    pub offset_ns: Option<f64>,
    /// Mean and standard deviation of the last offsets, ns.
    pub mean_ns: Option<f64>,
    /// See [`GnssStatus::mean_ns`].
    pub std_ns: Option<f64>,
    /// The frequency adjustment set (steering), ppb.
    pub freq_ppb: Option<f64>,
    /// The last second labelled, Unix seconds (UTC).
    pub label_unix: Option<i64>,
    /// TAI − UTC in use and its source.
    pub utc_offset: UtcOffset,
    /// Time in holdover, ns.
    pub holdover_ns: Option<i64>,
    /// The error bound stated in holdover, ns (3σ), when the servo has one.
    pub holdover_bound_ns: Option<f64>,
    /// The clock's quality, as can be shown.
    pub quality: Quality,
    /// The pulse filter's counts.
    pub pulses: PulseCounts,
    /// The labelling's counts.
    pub labels: LabelCounts,
    /// Steps asked of the PHC.
    pub steps: u64,
    /// Whether the receiver's last RMC said it had no fix.
    pub no_fix: bool,
    /// Time since the last sentence, ns (`None`: none yet).
    pub sentence_age_ns: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    phc_ns: i64,
    local_ns: i64,
}

/// The discipline. See the module's documentation.
pub struct GnssDiscipline {
    cfg: GnssConfig,
    filter: PulseFilter,
    servo: Option<Box<dyn Servo + Send>>,
    state: GnssState,
    pending: Option<Pending>,
    /// The last pulse used: PHC time and local time.
    last_pulse: Option<Pending>,
    /// The local time of the last pulse the filter passed.
    last_seen_local: Option<i64>,
    /// The PHC's second (on its timescale) of the last pulse used.
    last_second: Option<i64>,
    /// Labels disagreeing with the count, in a row, with the last one's
    /// difference from it, and whether the run began at a month start
    /// where a leap second may fall.
    disagree: (u32, i64, bool),
    /// The local time of the last sentence of any kind.
    last_sentence_local: Option<i64>,
    recent: Recent,
    offset_ns: Option<f64>,
    label_unix: Option<i64>,
    holdover_since: Option<i64>,
    holdover_bound_ns: Option<f64>,
    no_fix: bool,
    labels: LabelCounts,
    steps: u64,
    actions: Vec<Action>,
    /// The clock is to be pulled in afresh (after a loss, or a run of
    /// labels believed): a first offset beyond the first-step threshold
    /// is stepped out and the servo starts again.
    relock: bool,
}

impl GnssDiscipline {
    /// A discipline, the PHC's frequency adjustment set now being
    /// `current_freq_ppb`.
    pub fn new(mut cfg: GnssConfig, current_freq_ppb: f64) -> Self {
        if let Some(cap) = cfg.oscillator.unmeasured_holdover_max_s {
            cfg.holdover_max_ns = cfg.holdover_max_ns.min(i64::from(cap) * NS);
        }
        let servo = cfg.steer.then(|| {
            let mut s = make_servo(
                cfg.servo,
                cfg.steps,
                StampSource::Pps,
                cfg.oscillator,
                current_freq_ppb,
            );
            s.set_interval(1.0);
            s
        });
        GnssDiscipline {
            filter: PulseFilter::new(cfg.pulses),
            cfg,
            servo,
            state: GnssState::WaitingForPulse,
            pending: None,
            last_pulse: None,
            last_seen_local: None,
            last_second: None,
            disagree: (0, 0, false),
            last_sentence_local: None,
            recent: Recent::default(),
            offset_ns: None,
            label_unix: None,
            holdover_since: None,
            holdover_bound_ns: None,
            no_fix: false,
            labels: LabelCounts::default(),
            steps: 0,
            actions: Vec::new(),
            relock: false,
        }
    }

    /// The actions asked since the last call, in order: apply each to the
    /// PHC.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// One external timestamp event: its PHC time, and the local time it
    /// corresponds to (through the PHC's mapping to the local clock), ns.
    pub fn event(&mut self, phc_ns: i64, local_ns: i64) {
        let Some(pulse) = self.filter.event(phc_ns) else {
            return;
        };
        // An edge's local time: the pulse is the first edge of a pair, the
        // event the second.
        let local_ns = local_ns - (phc_ns - pulse);
        self.last_seen_local = Some(local_ns);
        if let Some(p) = self.pending.take() {
            // Its window has not run out (no tick yet): no sentence came.
            self.resolve(p, None);
        }
        self.pending = Some(Pending {
            phc_ns: pulse,
            local_ns,
        });
        if matches!(
            self.state,
            GnssState::WaitingForPulse | GnssState::FreeRunning
        ) {
            self.state = GnssState::WaitingForLabel;
        }
    }

    /// One sentence's time, and the local time it was received, ns.
    pub fn sentence(&mut self, time: NmeaTime, local_ns: i64) {
        self.last_sentence_local = Some(local_ns);
        if time.valid == Some(false) {
            self.labels.no_fix += 1;
            self.no_fix = true;
            // The pulse it would label is not traceable.
            self.pending = None;
            return;
        }
        if time.valid == Some(true) {
            self.no_fix = false;
        }
        if !time.whole || self.no_fix {
            return;
        }
        if let Some(p) = self.pending {
            let after = local_ns - p.local_ns;
            if (0..=self.cfg.label_window_ns).contains(&after) {
                self.pending = None;
                self.resolve(p, Some(time));
            }
        }
    }

    /// The passing of time, local ns: call it a few times a second.
    pub fn tick(&mut self, local_ns: i64) {
        if let Some(p) = self.pending {
            if local_ns - p.local_ns > self.cfg.label_window_ns {
                self.pending = None;
                self.resolve(p, None);
            }
        }
        let since = self.last_seen_local.map(|t| local_ns - t);
        let no_pulses = since.is_none_or(|s| s > self.cfg.holdover_after_ns);
        let lost = no_pulses || self.untraceable(local_ns);
        match self.state {
            GnssState::Locked if lost => self.enter_holdover(local_ns),
            GnssState::Locking | GnssState::WaitingForLabel if lost => {
                self.state = if no_pulses {
                    GnssState::WaitingForPulse
                } else {
                    GnssState::WaitingForLabel
                };
                self.recent.clear();
                self.relock = true;
            }
            GnssState::Holdover => self.age_holdover(local_ns),
            _ => {}
        }
    }

    /// Whether pulses now are not traceable: the receiver says it has no
    /// fix, or its sentences have stopped.
    fn untraceable(&self, local_ns: i64) -> bool {
        self.no_fix || self.sentences_stopped(local_ns)
    }

    fn sentences_stopped(&self, local_ns: i64) -> bool {
        self.cfg.sentence_timeout_ns.is_some_and(|limit| {
            self.last_sentence_local
                .is_none_or(|t| local_ns - t > limit)
        })
    }

    fn enter_holdover(&mut self, local_ns: i64) {
        self.state = GnssState::Holdover;
        self.relock = true;
        self.holdover_since = Some(self.last_pulse.map_or(local_ns, |p| p.local_ns));
        if let Some(servo) = &mut self.servo {
            let f = servo.enter_holdover();
            self.actions.push(Action::SetFrequency(f));
        }
        self.age_holdover(local_ns);
    }

    fn age_holdover(&mut self, local_ns: i64) {
        let since = self.holdover_since.unwrap_or(local_ns);
        let elapsed = local_ns - since;
        self.holdover_bound_ns = self
            .servo
            .as_ref()
            .and_then(|s| s.uncertainty(elapsed as f64 / NS as f64))
            .map(|sd| 3.0 * sd + self.recent.mean().unwrap_or(0.0).abs());
        if holdover_ends(
            elapsed,
            self.holdover_bound_ns,
            self.cfg.holdover_max_ns,
            self.cfg.holdover_limit_ns,
        ) {
            self.state = GnssState::FreeRunning;
            self.recent.clear();
            self.last_second = None;
        }
    }

    /// TAI (or UTC) seconds of the second labelled `unix`.
    fn scale_second(&self, unix: i64) -> i64 {
        match self.cfg.timescale {
            Timescale::Tai => unix + i64::from(self.cfg.utc_offset.seconds),
            Timescale::Utc => unix,
        }
    }

    fn resolve(&mut self, p: Pending, label: Option<NmeaTime>) {
        if label.is_none() && self.untraceable(p.local_ns) {
            self.labels.untraceable += 1;
            return;
        }
        // The PHC's own count: the second after the last one used, as many
        // seconds on as have passed.
        let counted = match (self.last_second, self.last_pulse) {
            (Some(s), Some(last)) => Some(s + (p.phc_ns - last.phc_ns + NS / 2).div_euclid(NS)),
            _ => None,
        };
        let second = match (label, counted) {
            (None, None) if self.cfg.seconds_from_clock => {
                self.labels.from_clock += 1;
                (p.phc_ns + NS / 2).div_euclid(NS)
            }
            (None, None) => {
                self.labels.unlabelled += 1;
                return;
            }
            (None, Some(c)) => {
                self.labels.from_count += 1;
                c
            }
            (Some(t), None) => {
                self.labels.agreed += 1;
                self.label_unix = Some(t.unix_seconds);
                let s = self.scale_second(t.unix_seconds);
                self.after_label(&t);
                s
            }
            (Some(t), Some(c)) => {
                let s = self.scale_second(t.unix_seconds);
                self.label_unix = Some(t.unix_seconds);
                if s == c {
                    self.labels.agreed += 1;
                    self.disagree = (0, 0, false);
                    self.after_label(&t);
                    c
                } else {
                    let diff = s - c;
                    // Any label of the run near a month's end: an inserted
                    // second shows as 23:59:59 twice, a removed one as
                    // 00:00:00 early.
                    let near = may_leap_at(t.unix_seconds);
                    let (run, from_month_start) = if self.disagree.0 > 0 && self.disagree.1 == diff
                    {
                        (self.disagree.0 + 1, self.disagree.2 || near)
                    } else {
                        (1, near)
                    };
                    if run < self.cfg.label_confirm {
                        self.labels.disagreed += 1;
                        self.disagree = (run, diff, from_month_start);
                        c
                    } else if from_month_start
                        && diff.abs() == 1
                        && self.cfg.timescale == Timescale::Tai
                    {
                        // A leap second the sentences did not mark with
                        // 60 (or a removed one), confirmed: UTC moved, TAI
                        // did not.
                        self.cfg.utc_offset = self.cfg.utc_offset.after_leap(-diff as i32);
                        self.labels.leaps += 1;
                        self.disagree = (0, 0, false);
                        self.labels.agreed += 1;
                        c
                    } else {
                        self.labels.believed += 1;
                        self.disagree = (0, 0, false);
                        self.relock = true;
                        self.after_label(&t);
                        s
                    }
                }
            }
        };
        self.use_pulse(p, second);
    }

    /// A sentence naming second 60: TAI − UTC grows by one after it.
    fn after_label(&mut self, t: &NmeaTime) {
        if t.leap && self.cfg.timescale == Timescale::Tai {
            self.cfg.utc_offset = self.cfg.utc_offset.after_leap(1);
            self.labels.leaps += 1;
        }
    }

    fn use_pulse(&mut self, p: Pending, second: i64) {
        let offset = p.phc_ns - second * NS;
        self.last_pulse = Some(p);
        self.last_second = Some(second);
        self.offset_ns = Some(offset as f64);
        self.holdover_since = None;
        self.holdover_bound_ns = None;
        let mut servo_locked = true;
        let relock = std::mem::take(&mut self.relock);
        if let Some(servo) = &mut self.servo {
            let threshold = self.cfg.steps.first_step_threshold_ns;
            if relock && threshold > 0.0 && offset.abs() as f64 > threshold {
                // Pulled in afresh: step the error out, start the servo
                // again from the frequency it holds.
                self.actions.push(Action::Step(-offset));
                self.filter.shift(-offset);
                if let Some(lp) = &mut self.last_pulse {
                    lp.phc_ns -= offset;
                }
                self.steps += 1;
                self.recent.clear();
                servo.reset();
                self.state = GnssState::Locking;
                return;
            }
            let d = servo.sample(&Sample {
                local_ns: p.phc_ns,
                offset_ns: offset as f64,
                delay_ns: None,
                source: StampSource::Pps,
            });
            servo_locked = d.state == ServoState::Locked;
            if d.state == ServoState::Jump && d.step_ns != 0.0 {
                let by = d.step_ns.round() as i64;
                self.actions.push(Action::Step(by));
                self.filter.shift(by);
                if let Some(lp) = &mut self.last_pulse {
                    lp.phc_ns += by;
                }
                self.steps += 1;
                self.recent.clear();
                self.offset_ns = Some((offset + by) as f64);
            }
            self.actions.push(Action::SetFrequency(d.freq_ppb));
        }
        if let Some(o) = self.offset_ns {
            self.recent.push(o);
        }
        let n = self.cfg.locked_count;
        let tight = self.recent.len() >= n
            && self
                .recent
                .last(n)
                .all(|o| o.abs() <= self.cfg.locked_within_ns);
        self.state = if tight && servo_locked {
            GnssState::Locked
        } else {
            GnssState::Locking
        };
    }

    /// The receiver's count of leap seconds (GPS − UTC, from gpsd): taken
    /// as TAI − UTC when the figure in use came from no better source
    /// (the kernel's or the built-in one).
    pub fn offer_receiver_offset(&mut self, gps_utc: i32) {
        use super::utc_offset::{OffsetSource, GPS_TAI_SECONDS, MIN_GPS_UTC_SECONDS};
        if matches!(
            self.cfg.utc_offset.source,
            OffsetSource::BuiltIn | OffsetSource::Kernel
        ) && (MIN_GPS_UTC_SECONDS..100).contains(&gps_utc)
        {
            self.cfg.utc_offset = UtcOffset {
                seconds: gps_utc + GPS_TAI_SECONDS,
                source: OffsetSource::Receiver,
            };
        }
    }

    /// The frequency to leave set when it stops (the servo's holdover
    /// frequency); `None` when observing.
    pub fn leave(&mut self) -> Option<f64> {
        self.servo.as_mut().map(|s| s.enter_holdover())
    }

    /// The status now (`local_ns`: the local time, for holdover's age).
    pub fn status(&self, local_ns: i64) -> GnssStatus {
        GnssStatus {
            state: self.state,
            offset_ns: self.offset_ns,
            mean_ns: self.recent.mean(),
            std_ns: self.recent.std(),
            freq_ppb: self.servo.as_ref().map(|s| s.freq_ppb()),
            label_unix: self.label_unix,
            utc_offset: self.cfg.utc_offset.clone(),
            holdover_ns: self.holdover_since.map(|s| local_ns - s),
            holdover_bound_ns: self.holdover_bound_ns,
            quality: self.quality(),
            pulses: self.filter.counts(),
            labels: self.labels,
            steps: self.steps,
            no_fix: self.no_fix,
            sentence_age_ns: self.last_sentence_local.map(|t| local_ns - t),
        }
    }

    /// The clock's quality as can be shown (see the module's
    /// documentation).
    pub fn quality(&self) -> Quality {
        match self.state {
            GnssState::Locked => {
                let mean = self.recent.mean().unwrap_or(0.0).abs();
                let std = self.recent.std();
                let accuracy = match (self.cfg.receiver_accuracy_ns, std) {
                    (Some(rx), Some(sd)) => quality::accuracy_for(rx + mean + 3.0 * sd),
                    _ => quality::ACCURACY_UNKNOWN,
                };
                let variance = match std {
                    Some(sd) if self.recent.len() >= 4 => {
                        quality::offset_scaled_log_variance((sd * 1e-9).powi(2))
                    }
                    _ => quality::VARIANCE_UNKNOWN,
                };
                Quality {
                    class: quality::CLASS_PRIMARY,
                    accuracy,
                    variance,
                }
            }
            GnssState::Holdover => Quality {
                class: quality::CLASS_HOLDOVER,
                accuracy: match (self.cfg.receiver_accuracy_ns, self.holdover_bound_ns) {
                    (Some(rx), Some(b)) => quality::accuracy_for(rx + b),
                    _ => quality::ACCURACY_UNKNOWN,
                },
                variance: quality::VARIANCE_UNKNOWN,
            },
            _ => Quality::free_running(),
        }
    }
}

/// Whether a label at `unix` (UTC) is within a second of the start of a
/// month whose eve may hold a leap second (30 June, 31 December).
fn may_leap_at(unix: i64) -> bool {
    (unix - 1..=unix + 1).any(|u| u.rem_euclid(86_400) == 0 && ends_june_or_december(u - 1))
}

/// Whether holdover, `elapsed_ns` in, is over: past `max_ns`, or the
/// servo's bound past `limit_ns`, or no bound at all (a servo that cannot
/// say how far it may have drifted states no holdover).
fn holdover_ends(elapsed_ns: i64, bound_ns: Option<f64>, max_ns: i64, limit_ns: f64) -> bool {
    match bound_ns {
        None => true,
        Some(b) => elapsed_ns > max_ns || b > limit_ns,
    }
}

#[cfg(test)]
mod tests;
