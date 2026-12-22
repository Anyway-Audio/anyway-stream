// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Simulated runs: a PHC with a frequency error and a starting offset, a
//! receiver's pulses stamped on it, and its sentences, all synthetic.

use super::*;
use crate::phc_tools::nmea::{self, days_from_civil, SentenceKind};

const MS: i64 = 1_000_000;

/// A PHC, a receiver and the discipline under test.
struct Sim {
    d: GnssDiscipline,
    /// PHC − true time (TAI), ns.
    err: f64,
    /// The frequency adjustment set, ppb, and the clock's own error, ppb.
    freq: f64,
    drift_ppb: f64,
    /// The UTC second of the last pulse (Unix).
    utc: i64,
    /// TAI − UTC as the world has it.
    tai_utc: i64,
    /// Local time of the last pulse, ns.
    at: i64,
    /// Both edges, the pulse this wide, ns.
    width: Option<i64>,
    seed: u64,
    actions: Vec<Action>,
}

impl Sim {
    fn new(cfg: GnssConfig, err: f64, drift_ppb: f64) -> Sim {
        Sim {
            d: GnssDiscipline::new(cfg, 0.0),
            err,
            freq: 0.0,
            drift_ppb,
            utc: days_from_civil(2026, 12, 22) * 86_400,
            tai_utc: 37,
            at: 5_000 * NS,
            width: None,
            seed: 3,
            actions: Vec::new(),
        }
    }

    fn apply(&mut self) {
        for a in self.d.take_actions() {
            match a {
                Action::Step(by) => self.err += by as f64,
                Action::SetFrequency(f) => self.freq = f,
                other => panic!("{other:?}"),
            }
            self.actions.push(a);
        }
    }

    fn jitter(&mut self) -> f64 {
        self.seed = self
            .seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.seed >> 33) % 21) as f64 - 10.0
    }

    /// One second: the clock runs, then (if `pulse`) the receiver pulses,
    /// then (if `label` is given) a sentence names that UTC second
    /// (normally `utc`) 200 ms later.
    fn second_with(&mut self, pulse: bool, label: Option<NmeaTime>) {
        self.err += self.drift_ppb + self.freq;
        self.utc += 1;
        self.at += NS;
        if pulse {
            let tai = self.utc + self.tai_utc;
            let phc = tai * NS + (self.err + self.jitter()).round() as i64;
            match self.width {
                None => self.d.event(phc, self.at),
                Some(w) => {
                    self.d.event(phc, self.at);
                    self.d.event(phc + w, self.at + w);
                }
            }
            self.apply();
        }
        self.d.tick(self.at + 150 * MS);
        self.apply();
        if let Some(t) = label {
            self.d.sentence(t, self.at + 200 * MS);
            self.apply();
        }
        self.d.tick(self.at + 950 * MS);
        self.apply();
    }

    fn label(&self, utc: i64) -> NmeaTime {
        NmeaTime {
            unix_seconds: utc,
            leap: false,
            whole: true,
            valid: Some(true),
            kind: SentenceKind::Rmc,
        }
    }

    fn second(&mut self) {
        let t = self.label(self.utc + 1);
        self.second_with(true, Some(t));
    }

    fn seconds(&mut self, n: usize) {
        for _ in 0..n {
            self.second();
        }
    }

    fn status(&self) -> GnssStatus {
        self.d.status(self.at + 950 * MS)
    }
}

fn locked_sim(kind: ServoKind) -> Sim {
    let mut s = Sim::new(
        GnssConfig {
            servo: kind,
            ..GnssConfig::default()
        },
        // 4.2 ms off, 30 ppm fast.
        4_200_000.0,
        30_000.0,
    );
    s.seconds(90);
    s
}

#[test]
fn locks_from_far_off_with_either_servo() {
    for kind in [ServoKind::Kalman, ServoKind::Pi] {
        let s = locked_sim(kind);
        let st = s.status();
        assert_eq!(st.state, GnssState::Locked, "{kind:?}: {st:?}");
        assert!(st.steps >= 1, "{kind:?}: stepped in");
        assert!(s.err.abs() < 100.0, "{kind:?}: {} ns", s.err);
        assert!((s.freq + 30_000.0).abs() < 20.0, "{kind:?}: {}", s.freq);
        assert_eq!(st.labels.disagreed, 0);
        assert_eq!(st.utc_offset.seconds, 37);
        // Locked: class 6; accuracy unknown without the receiver's figure;
        // a measured variance.
        assert_eq!(st.quality.class, quality::CLASS_PRIMARY);
        assert_eq!(st.quality.accuracy, quality::ACCURACY_UNKNOWN);
        assert_ne!(st.quality.variance, quality::VARIANCE_UNKNOWN);
    }
}

#[test]
fn a_known_receiver_accuracy_gives_a_clock_accuracy() {
    let mut s = Sim::new(
        GnssConfig {
            receiver_accuracy_ns: Some(20.0),
            ..GnssConfig::default()
        },
        1_000.0,
        5_000.0,
    );
    s.seconds(60);
    let q = s.status().quality;
    assert_eq!(q.class, quality::CLASS_PRIMARY);
    // 20 ns plus tens of ns of tracking: "within 100 ns" (0x21).
    assert!(q.accuracy <= 0x22, "{:#x}", q.accuracy);
    assert!(quality::accuracy_bound_ns(q.accuracy).unwrap() >= 20.0);
}

#[test]
fn lost_pulses_bring_holdover_then_free_running() {
    let mut s = Sim::new(
        GnssConfig {
            holdover_max_ns: 60 * NS,
            // The limit by time, not by the bound (a crystal's bound
            // passes 1 µs within half a minute).
            holdover_limit_ns: 100_000.0,
            receiver_accuracy_ns: Some(20.0),
            ..GnssConfig::default()
        },
        4_200_000.0,
        30_000.0,
    );
    s.seconds(90);
    assert_eq!(s.status().state, GnssState::Locked);
    let before = s.actions.len();
    // A second without a pulse: still locked (2.5 s allowed).
    s.second_with(false, None);
    assert_eq!(s.status().state, GnssState::Locked);
    s.second_with(false, None);
    let st = s.status();
    assert_eq!(st.state, GnssState::Holdover);
    // The holdover frequency was set.
    assert!(s.actions[before..]
        .iter()
        .any(|a| matches!(a, Action::SetFrequency(_))));
    assert_eq!(st.quality.class, quality::CLASS_HOLDOVER);
    // Kalman states a bound, so an accuracy, never a variance.
    assert!(st.holdover_bound_ns.is_some());
    assert_ne!(st.quality.accuracy, quality::ACCURACY_UNKNOWN);
    assert_eq!(st.quality.variance, quality::VARIANCE_UNKNOWN);
    let early = st.holdover_bound_ns.unwrap();
    s.seconds_without_pulses(30);
    let st = s.status();
    assert_eq!(st.state, GnssState::Holdover);
    assert!(st.holdover_bound_ns.unwrap() > early, "the bound grows");
    // Past the holdover limit: free running, nothing claimed.
    s.seconds_without_pulses(40);
    let st = s.status();
    assert_eq!(st.state, GnssState::FreeRunning);
    assert_eq!(st.quality, Quality::free_running());
    // The pulses return: locked again.
    s.seconds(40);
    let st = s.status();
    assert_eq!(st.state, GnssState::Locked, "{st:?}");
    assert!(s.err.abs() < 200.0, "{}", s.err);
}

impl Sim {
    fn seconds_without_pulses(&mut self, n: usize) {
        for _ in 0..n {
            self.second_with(false, None);
        }
    }

    fn seconds_without_sentences(&mut self, n: usize) {
        for _ in 0..n {
            self.second_with(true, None);
        }
    }
}

#[test]
fn a_bad_nmea_second_is_passed_over() {
    let mut s = locked_sim(ServoKind::Kalman);
    let steps = s.status().steps;
    // One sentence a second late, one a second early.
    let t = s.label(s.utc + 2);
    s.second_with(true, Some(t));
    let t = s.label(s.utc);
    s.second_with(true, Some(t));
    s.seconds(5);
    let st = s.status();
    assert_eq!(st.labels.disagreed, 2);
    assert_eq!(st.labels.believed, 0);
    assert_eq!(st.steps, steps, "no step for a bad label");
    assert_eq!(st.state, GnssState::Locked);
    assert!(s.err.abs() < 100.0);
}

#[test]
fn labels_that_keep_disagreeing_are_believed() {
    let mut s = locked_sim(ServoKind::Kalman);
    let steps = s.status().steps;
    // The receiver now says every second is 5 s later (it was wrong
    // before, or the clock was).
    for _ in 0..30 {
        let t = s.label(s.utc + 1 + 5);
        s.second_with(true, Some(t));
    }
    let st = s.status();
    assert_eq!(st.labels.disagreed, 2);
    assert_eq!(st.labels.believed, 1);
    assert!(st.steps > steps);
    // The clock is now 5 s ahead of the true time, as the labels say.
    assert!((s.err - 5e9).abs() < 1_000.0, "{}", s.err);
    assert_eq!(st.state, GnssState::Locked, "{st:?}");
}

#[test]
fn pulses_without_sentences_are_labelled_from_the_count() {
    let mut s = locked_sim(ServoKind::Kalman);
    for _ in 0..4 {
        s.second_with(true, None);
    }
    let st = s.status();
    assert_eq!(st.labels.from_count, 4);
    assert_eq!(st.state, GnssState::Locked);
    assert!(s.err.abs() < 100.0);
    // The sentences have stopped (5 s): the pulses are no longer taken
    // and the clock no longer claims lock.
    s.seconds_without_sentences(20);
    let st = s.status();
    assert_eq!(st.state, GnssState::Holdover, "{st:?}");
    assert!(st.labels.untraceable >= 18, "{:?}", st.labels);
    assert!(st.holdover_ns.unwrap() > 15 * NS, "holdover ages");
    // They return: locked again.
    s.seconds(20);
    assert_eq!(s.status().state, GnssState::Locked);
    // Before any label nothing can be used.
    let mut fresh = Sim::new(GnssConfig::default(), 0.0, 0.0);
    for _ in 0..5 {
        fresh.second_with(true, None);
    }
    let st = fresh.status();
    assert_eq!(st.state, GnssState::WaitingForLabel);
    assert_eq!(st.labels.untraceable, 5, "no sentence yet");
    assert_eq!(st.quality, Quality::free_running());
}

#[test]
fn a_receiver_without_a_fix_is_not_followed() {
    let mut s = locked_sim(ServoKind::Kalman);
    for _ in 0..5 {
        let mut t = s.label(s.utc + 1);
        t.valid = Some(false);
        s.second_with(true, Some(t));
    }
    let st = s.status();
    assert!(st.no_fix);
    assert_eq!(st.state, GnssState::Holdover);
    assert_eq!(st.quality.class, quality::CLASS_HOLDOVER);
    // The fix returns.
    s.seconds(20);
    assert_eq!(s.status().state, GnssState::Locked);
}

#[test]
fn pulses_after_a_no_fix_sentence_are_dropped_until_a_fix() {
    let mut s = locked_sim(ServoKind::Kalman);
    let mut t = s.label(s.utc + 1);
    t.valid = Some(false);
    s.second_with(true, Some(t));
    let from_count = s.status().labels.from_count;
    let n = s.actions.len();
    // The sentences stop, the pulses go on.
    s.seconds_without_sentences(10);
    let st = s.status();
    assert_eq!(st.state, GnssState::Holdover);
    assert_eq!(st.labels.from_count, from_count, "none labelled");
    assert_eq!(st.labels.untraceable, 10);
    assert!(st.holdover_ns.unwrap() >= 10 * NS, "holdover ages");
    assert!(
        !s.actions[n..].iter().any(|a| matches!(a, Action::Step(_))),
        "nothing steers"
    );
}

#[test]
fn a_servo_without_a_bound_states_no_holdover() {
    // PI holds its frequency but cannot say how far the clock drifts.
    let mut s = locked_sim(ServoKind::Pi);
    s.seconds_without_pulses(3);
    let st = s.status();
    assert_eq!(st.state, GnssState::FreeRunning);
    assert_eq!(st.quality, Quality::free_running());
    // Observing: no servo, no holdover either.
    let mut s = Sim::new(
        GnssConfig {
            steer: false,
            ..GnssConfig::default()
        },
        30.0,
        0.0,
    );
    s.seconds(20);
    assert_eq!(s.status().state, GnssState::Locked);
    s.seconds_without_pulses(3);
    assert_eq!(s.status().state, GnssState::FreeRunning);
}

#[test]
fn holdover_ends_when_the_bound_passes_the_limit() {
    let run = |limit: f64| {
        let mut s = Sim::new(
            GnssConfig {
                holdover_limit_ns: limit,
                ..GnssConfig::default()
            },
            4_200_000.0,
            30_000.0,
        );
        s.seconds(90);
        s.seconds_without_pulses(3);
        let first = s.status();
        s.seconds_without_pulses(600);
        (first, s.status())
    };
    let (first, after) = run(1e9);
    assert_eq!(first.state, GnssState::Holdover);
    assert_eq!(after.state, GnssState::Holdover, "within the limit");
    let bound = after.holdover_bound_ns.unwrap();
    // A limit the bound passes within the 10 minutes, not at the start.
    let limit = (first.holdover_bound_ns.unwrap() + bound) / 2.0;
    let (first, after) = run(limit);
    assert_eq!(first.state, GnssState::Holdover);
    assert_eq!(after.state, GnssState::FreeRunning);
    // The pure rule.
    assert!(holdover_ends(0, None, NS, 1e9));
    assert!(!holdover_ends(NS, Some(10.0), NS, 10.0));
    assert!(holdover_ends(NS, Some(10.1), NS, 10.0));
    assert!(holdover_ends(NS + 1, Some(1.0), NS, 10.0));
}

#[test]
fn the_oscillator_sets_how_fast_the_holdover_bound_grows() {
    // The same clock and pulses; only the model differs.
    let bound_after = |oscillator: Oscillator, secs: usize| {
        let mut s = Sim::new(
            GnssConfig {
                oscillator,
                holdover_limit_ns: 1e12,
                ..GnssConfig::default()
            },
            4_200_000.0,
            30_000.0,
        );
        s.seconds(90);
        s.seconds_without_pulses(3 + secs);
        let st = s.status();
        assert_eq!(st.state, GnssState::Holdover);
        st.holdover_bound_ns.unwrap()
    };
    // The presets' figures as numbers: no cap on holdover's length.
    let tcxo_figures = Oscillator {
        unmeasured_holdover_max_s: None,
        ..Oscillator::TCXO
    };
    let ocxo_figures = Oscillator {
        unmeasured_holdover_max_s: None,
        ..Oscillator::OCXO
    };
    let crystal = bound_after(Oscillator::CRYSTAL, 300);
    let tcxo = bound_after(tcxo_figures, 300);
    let ocxo = bound_after(ocxo_figures, 300);
    assert!(tcxo < crystal / 2.0, "TCXO {tcxo} ns, crystal {crystal} ns");
    assert!(ocxo < tcxo, "OCXO {ocxo} ns, TCXO {tcxo} ns");
    // The default is the crystal.
    assert_eq!(GnssConfig::default().oscillator, Oscillator::CRYSTAL);
}

/// The clock class each second of a holdover begun after 90 s locked,
/// with nothing but `oscillator` to end class 7.
fn holdover_classes(oscillator: Oscillator, secs: usize) -> Vec<u8> {
    let mut s = Sim::new(
        GnssConfig {
            oscillator,
            // Neither the bound nor the configured maximum would end it.
            holdover_limit_ns: 1e12,
            receiver_accuracy_ns: Some(20.0),
            ..GnssConfig::default()
        },
        4_200_000.0,
        30_000.0,
    );
    s.seconds(90);
    // Holdover starts within 3 s of the last pulse.
    s.seconds_without_pulses(3);
    let mut classes = Vec::new();
    for _ in 0..secs {
        s.seconds_without_pulses(1);
        classes.push(s.status().quality.class);
    }
    classes
}

/// Class 7 at first and never past 20 s from the last pulse with the
/// preset; the same figures given as numbers are not capped.
fn capped_until_measured(preset: Oscillator, numbers: &str) {
    let classes = holdover_classes(preset, 120);
    assert_eq!(classes[0], quality::CLASS_HOLDOVER);
    let last7 = classes
        .iter()
        .rposition(|&c| c == quality::CLASS_HOLDOVER)
        .unwrap();
    assert!(last7 < 20, "class 7 until {} s", last7 + 1);
    assert!(classes[20..].iter().all(|&c| c != quality::CLASS_HOLDOVER));
    let given = holdover_classes(Oscillator::parse(numbers).unwrap(), 120);
    assert_eq!(given[119], quality::CLASS_HOLDOVER);
}

#[test]
fn a_tcxo_never_states_class_7_past_20_s() {
    capped_until_measured(Oscillator::TCXO, "3e-10,3e-10");
}

#[test]
fn a_ocxo_never_states_class_7_past_20_s() {
    capped_until_measured(Oscillator::OCXO, "1e-10,1e-11");
}

#[test]
fn an_inverted_pps_with_glitches_is_filtered_by_width() {
    let mut s = Sim::new(
        GnssConfig {
            pulses: PulseConfig {
                edge: Edge::Falling,
                width: Some((50 * MS, 150 * MS)),
                ..PulseConfig::default()
            },
            ..GnssConfig::default()
        },
        2_000_000.0,
        10_000.0,
    );
    s.width = Some(100 * MS);
    s.seconds(30);
    // A glitch: two edges 2 µs apart, mid-second.
    let glitch = (s.utc + 37) * NS + 500 * MS;
    s.d.event(glitch, s.at + 500 * MS);
    s.d.event(glitch + 2_000, s.at + 500 * MS);
    s.seconds(60);
    let st = s.status();
    assert_eq!(st.state, GnssState::Locked, "{st:?}");
    assert_eq!(st.pulses.bad_width, 2);
    assert!(s.err.abs() < 100.0, "{}", s.err);
}

#[test]
fn the_spacing_filter_drops_strays_and_follows_a_moved_pulse() {
    let mut f = PulseFilter::new(PulseConfig::default());
    assert_eq!(f.event(10 * NS), Some(10 * NS));
    assert_eq!(f.event(11 * NS + 20), Some(11 * NS + 20));
    // A stray 300 ms in.
    assert_eq!(f.event(11 * NS + 300 * MS), None);
    assert_eq!(f.event(12 * NS), Some(12 * NS));
    // A missed pulse: two seconds on is fine.
    assert_eq!(f.event(14 * NS), Some(14 * NS));
    // The receiver moves its pulse 40 ms: followed on the third.
    assert_eq!(f.event(15 * NS + 40 * MS), None);
    assert_eq!(f.event(16 * NS + 40 * MS), None);
    assert_eq!(f.event(17 * NS + 40 * MS), Some(17 * NS + 40 * MS));
    assert_eq!(f.event(18 * NS + 40 * MS), Some(18 * NS + 40 * MS));
    let c = f.counts();
    // The followed pulse was off the spacing too.
    assert_eq!((c.off_spacing, c.moved, c.pulses), (4, 1, 6));
    // A step of the clock moves what the filter holds.
    f.shift(-40 * MS);
    assert_eq!(f.event(19 * NS), Some(19 * NS));
}

#[test]
fn a_marked_leap_second_moves_tai_minus_utc_not_the_clock() {
    let end = days_from_civil(2027, 7, 1) * 86_400;
    let mut s = Sim::new(GnssConfig::default(), 0.0, 0.0);
    s.utc = end - 40;
    s.seconds(36); // to 23:59:56
    assert_eq!(s.status().state, GnssState::Locked);
    let steps = s.status().steps;
    s.seconds(3); // 57, 58, 59
                  // The inserted second: the world's TAI − UTC is 38 from here.
    let leap = NmeaTime {
        leap: true,
        ..s.label(end)
    };
    s.second_with(true, Some(leap));
    s.utc -= 1; // the leap second shared 00:00:00's Unix count
    s.tai_utc = 38;
    s.seconds(10);
    let st = s.status();
    assert_eq!(st.utc_offset.seconds, 38);
    assert_eq!(st.utc_offset.source.name(), "leap-seen(built-in)");
    assert_eq!(st.labels.leaps, 1);
    assert_eq!(st.labels.disagreed, 0);
    assert_eq!(st.steps, steps);
    assert_eq!(st.state, GnssState::Locked);
}

#[test]
fn a_marked_leap_second_as_the_first_label_counts() {
    // Starting on the leap second itself: no count yet to check it by.
    let end = days_from_civil(2027, 7, 1) * 86_400;
    let mut s = Sim::new(GnssConfig::default(), 0.0, 0.0);
    s.utc = end - 1;
    let leap = NmeaTime {
        leap: true,
        ..s.label(end)
    };
    s.second_with(true, Some(leap));
    assert_eq!(s.status().utc_offset.seconds, 38);
    assert_eq!(s.status().labels.leaps, 1);
}

#[test]
fn a_marked_leap_second_on_the_utc_timescale_leaves_the_offset() {
    let end = days_from_civil(2027, 7, 1) * 86_400;
    let mut s = Sim::new(
        GnssConfig {
            timescale: Timescale::Utc,
            ..GnssConfig::default()
        },
        0.0,
        0.0,
    );
    s.tai_utc = 0;
    s.utc = end - 40;
    s.seconds(39);
    let leap = NmeaTime {
        leap: true,
        ..s.label(end)
    };
    s.second_with(true, Some(leap));
    let st = s.status();
    assert_eq!(st.utc_offset.seconds, 37);
    assert_eq!(st.labels.leaps, 0);
}

#[test]
fn one_wrong_label_at_a_month_start_is_not_a_leap_second() {
    let end = days_from_civil(2027, 1, 1) * 86_400;
    let mut s = Sim::new(GnssConfig::default(), 4_200_000.0, 30_000.0);
    s.utc = end - 100;
    s.seconds(99); // to 23:59:59
    assert_eq!(s.status().state, GnssState::Locked);
    let steps = s.status().steps;
    // The pulse of 00:00:00, labelled 00:00:01 once.
    let t = s.label(s.utc + 2);
    s.second_with(true, Some(t));
    s.seconds(10);
    let st = s.status();
    assert_eq!(st.utc_offset.seconds, 37);
    assert_eq!(st.labels.leaps, 0);
    assert_eq!(st.labels.disagreed, 1);
    assert_eq!(st.steps, steps);
    assert_eq!(st.state, GnssState::Locked);
}

#[test]
fn an_unmarked_inserted_leap_second_shown_as_23_59_59_twice() {
    let end = days_from_civil(2027, 7, 1) * 86_400;
    let mut s = Sim::new(GnssConfig::default(), 0.0, 0.0);
    s.utc = end - 40;
    s.seconds(39); // to 23:59:59
    assert_eq!(s.status().state, GnssState::Locked);
    let steps = s.status().steps;
    // The inserted second, labelled 23:59:59 again; TAI − UTC 38 on.
    s.utc -= 1;
    s.tai_utc = 38;
    s.seconds(10);
    let st = s.status();
    assert_eq!(st.utc_offset.seconds, 38);
    assert_eq!(st.labels.leaps, 1);
    assert_eq!(st.labels.believed, 0);
    assert_eq!(st.steps, steps, "the clock is not stepped");
    assert!(s.err.abs() < 100.0, "{}", s.err);
    assert_eq!(st.state, GnssState::Locked);
}

#[test]
fn a_one_second_disagreement_mid_month_is_believed_not_a_leap() {
    let mut s = locked_sim(ServoKind::Kalman);
    let steps = s.status().steps;
    for _ in 0..20 {
        let t = s.label(s.utc + 2);
        s.second_with(true, Some(t));
    }
    let st = s.status();
    assert_eq!(st.utc_offset.seconds, 37);
    assert_eq!(st.labels.leaps, 0);
    assert_eq!(st.labels.believed, 1);
    assert!(st.steps > steps);
    // The rule itself: within a second of 1 January or 1 July only.
    let jan = days_from_civil(2027, 1, 1) * 86_400;
    for u in [jan - 1, jan, jan + 1] {
        assert!(may_leap_at(u), "{u}");
    }
    assert!(!may_leap_at(jan - 2));
    assert!(!may_leap_at(jan + 2));
    assert!(!may_leap_at(days_from_civil(2027, 2, 1) * 86_400));
}

#[test]
fn a_receiver_figure_under_18_is_not_taken() {
    let mut d = GnssDiscipline::new(GnssConfig::default(), 0.0);
    d.offer_receiver_offset(0);
    d.offer_receiver_offset(17);
    assert_eq!(d.status(0).utc_offset, UtcOffset::built_in());
    d.offer_receiver_offset(18);
    let o = d.status(0).utc_offset;
    assert_eq!(o.seconds, 37);
    assert_eq!(o.source.name(), "receiver");
}

#[test]
fn an_unmarked_removed_leap_second_is_seen_at_the_month_start() {
    let end = days_from_civil(2027, 1, 1) * 86_400;
    let mut s = Sim::new(GnssConfig::default(), 0.0, 0.0);
    s.utc = end - 40;
    s.seconds(38); // to 23:59:58
    assert_eq!(s.status().state, GnssState::Locked);
    let steps = s.status().steps;
    // 23:59:59 is removed: the next pulse is 00:00:00, TAI − UTC 36.
    s.utc += 1;
    s.tai_utc = 36;
    s.seconds(10);
    let st = s.status();
    assert_eq!(st.utc_offset.seconds, 36);
    assert_eq!(st.labels.leaps, 1);
    assert_eq!(st.steps, steps);
    assert_eq!(st.state, GnssState::Locked);
}

#[test]
fn observing_measures_and_rates_without_steering() {
    // Another program steers the clock well: 30 ns off, steady.
    let mut s = Sim::new(
        GnssConfig {
            steer: false,
            ..GnssConfig::default()
        },
        30.0,
        0.0,
    );
    s.seconds(20);
    let st = s.status();
    assert!(s.actions.is_empty(), "observing asks nothing");
    assert_eq!(st.freq_ppb, None);
    assert_eq!(st.state, GnssState::Locked);
    assert!((st.mean_ns.unwrap() - 30.0).abs() < 10.0);
    assert_eq!(st.quality.class, quality::CLASS_PRIMARY);
    // Pulses stop: with no servo there is no bound to state, so no
    // holdover.
    s.seconds_without_pulses(4);
    let st = s.status();
    assert_eq!(st.state, GnssState::FreeRunning);
    assert_eq!(st.quality, Quality::free_running());
}

#[test]
fn sentences_through_the_parser_label_pulses() {
    let mut s = Sim::new(GnssConfig::default(), 50_000.0, 1_000.0);
    for _ in 0..40 {
        let utc = s.utc + 1;
        let (y, m, d) = nmea::civil_from_days(utc.div_euclid(86_400));
        let sod = utc.rem_euclid(86_400);
        let body = format!(
            "GNZDA,{:02}{:02}{:02}.00,{d:02},{m:02},{y},00,00",
            sod / 3600,
            sod / 60 % 60,
            sod % 60
        );
        let line = format!("${body}*{:02X}", nmea::checksum(body.as_bytes()));
        let t = nmea::parse(&line).unwrap();
        s.second_with(true, Some(t));
    }
    assert_eq!(s.status().state, GnssState::Locked);
    assert!(s.err.abs() < 100.0);
}

#[test]
fn observing_without_sentences_takes_seconds_from_the_clock() {
    let mut s = Sim::new(
        GnssConfig {
            steer: false,
            seconds_from_clock: true,
            sentence_timeout_ns: None,
            ..GnssConfig::default()
        },
        -45.0,
        0.0,
    );
    for _ in 0..10 {
        s.second_with(true, None);
    }
    let st = s.status();
    assert_eq!(st.state, GnssState::Locked);
    assert_eq!(st.labels.from_clock, 1, "the first; the count after");
    assert_eq!(st.labels.from_count, 9);
    assert!((st.mean_ns.unwrap() + 45.0).abs() < 10.0);
}
