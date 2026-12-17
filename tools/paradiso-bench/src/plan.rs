// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The plans, the steps they are made of, and the rule each step is
//! judged by. No I/O: the runner measures, this decides.

use crate::figures::{EventFigures, PtpFigures, RecvFigures, SendFigures, Spread};
use crate::report::{Figure, Outcome, StepReport};
use crate::wire::{Limits, Side, MAX_STREAM_SECONDS, OPEN_SESSION_MINUTES, OPEN_STREAM_SECONDS};

/// How long each side waits for its PTP clock to lock.
pub const PTP_LOCK_S: u64 = 30;
/// A soak's default length each way: 60 minutes.
pub const SOAK_DEFAULT_MINUTES: u32 = 60;
/// Streams this long or longer print a progress line each minute.
pub const PROGRESS_S: u32 = 60;
/// Frames a second, and in one packet.
pub const RATE: u64 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    Quick,
    Standard,
    Soak,
}

impl PlanKind {
    pub fn word(self) -> &'static str {
        match self {
            PlanKind::Quick => "quick",
            PlanKind::Standard => "standard",
            PlanKind::Soak => "soak",
        }
    }
}

/// Changes to a plan's lengths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanOptions {
    /// Each stream of `quick` and `standard` (and of `soak` before its
    /// soak) runs this long instead.
    pub stream_seconds: Option<u32>,
    /// The soak's length each way, at most 24 h.
    pub soak_minutes: u32,
}

impl Default for PlanOptions {
    fn default() -> Self {
        PlanOptions {
            stream_seconds: None,
            soak_minutes: SOAK_DEFAULT_MINUTES,
        }
    }
}

/// Which way a stream goes: A is the machine that runs the plan, B the
/// one that listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    AToB,
    BToA,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSpec {
    pub direction: Direction,
    pub seconds: u32,
    pub channels: u16,
    pub soak: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepSpec {
    Hello,
    Ptp,
    Stream(StreamSpec),
}

fn seconds_text(seconds: u32) -> String {
    match seconds {
        s if s % 3600 == 0 => format!("{} h", s / 3600),
        s if s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}

impl StepSpec {
    pub fn name(&self) -> String {
        match self {
            StepSpec::Hello => "hello".into(),
            StepSpec::Ptp => "ptp".into(),
            StepSpec::Stream(s) => format!(
                "{}stream {}, {} channel{}, {}",
                if s.soak { "soak: " } else { "" },
                match s.direction {
                    Direction::AToB => "A->B",
                    Direction::BToA => "B->A",
                },
                s.channels,
                if s.channels == 1 { "" } else { "s" },
                seconds_text(s.seconds)
            ),
        }
    }

    pub fn key(&self) -> String {
        match self {
            StepSpec::Hello => "hello".into(),
            StepSpec::Ptp => "ptp".into(),
            StepSpec::Stream(s) => format!(
                "{}stream_{}_{}ch",
                if s.soak { "soak_" } else { "" },
                match s.direction {
                    Direction::AToB => "a_to_b",
                    Direction::BToA => "b_to_a",
                },
                s.channels
            ),
        }
    }
}

/// The steps of a plan, in order.
pub fn steps(kind: PlanKind, options: &PlanOptions) -> Vec<StepSpec> {
    let stream = |direction, seconds: u32, channels, soak| {
        StepSpec::Stream(StreamSpec {
            direction,
            seconds: seconds.clamp(1, MAX_STREAM_SECONDS),
            channels,
            soak,
        })
    };
    let both = |seconds, channels, soak| {
        [
            stream(Direction::AToB, seconds, channels, soak),
            stream(Direction::BToA, seconds, channels, soak),
        ]
    };
    let mut plan = vec![StepSpec::Hello, StepSpec::Ptp];
    match kind {
        PlanKind::Quick => plan.extend(both(options.stream_seconds.unwrap_or(30), 2, false)),
        PlanKind::Standard | PlanKind::Soak => {
            plan.extend(both(options.stream_seconds.unwrap_or(600), 2, false));
            plan.extend(both(options.stream_seconds.unwrap_or(120), 8, false));
        }
    }
    if kind == PlanKind::Soak {
        let seconds = options.soak_minutes.saturating_mul(60);
        plan.extend(both(seconds, 2, true));
    }
    plan
}

/// Time a plan spends apart from its streams, at most: SAP listened to
/// before the first ([`crate::heard::SAP_WAIT`]) and the PTP step
/// ([`PTP_LOCK_S`], its settling and exchanges).
const OVERHEAD_S: u64 = 35 + PTP_LOCK_S + 5;
/// Time each stream step spends around its stream, at most: getting
/// ready, the receiver's finish, and reading the figures.
const STREAM_OVERHEAD_S: u64 = 20;

/// How long a plan's session lasts, at most, in seconds: what a listener's
/// session limit is held against.
pub fn estimated_seconds(steps: &[StepSpec]) -> u64 {
    OVERHEAD_S
        + steps
            .iter()
            .map(|step| match step {
                StepSpec::Stream(s) => s.seconds as u64 + STREAM_OVERHEAD_S,
                _ => 0,
            })
            .sum::<u64>()
}

fn longest_stream(steps: &[StepSpec]) -> u32 {
    steps
        .iter()
        .filter_map(|step| match step {
            StepSpec::Stream(s) => Some(s.seconds),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Why a plan cannot run against a listener without a token (streams of
/// at most 15 min, a session of at most 60 min), if it cannot: said
/// before anything starts.
pub fn open_limits_problem(steps: &[StepSpec]) -> Option<String> {
    limits_problem(
        steps,
        &Limits {
            stream_s: OPEN_STREAM_SECONDS,
            session_s: OPEN_SESSION_MINUTES as u64 * 60,
        },
    )
    .map(|why| {
        format!(
            "{why}. A listener without a token allows streams of at most {} min and a session of \
             at most {OPEN_SESSION_MINUTES} min: give the same --token on both sides (and the \
             listener a --max-session long enough)",
            OPEN_STREAM_SECONDS / 60
        )
    })
}

/// Why a plan cannot run within a listener's limits, if it cannot.
pub fn limits_problem(steps: &[StepSpec], limits: &Limits) -> Option<String> {
    let longest = longest_stream(steps);
    if longest > limits.stream_s {
        return Some(format!(
            "the plan has a stream of {}, and the listener allows {} at most",
            seconds_text(longest),
            seconds_text(limits.stream_s)
        ));
    }
    let estimate = estimated_seconds(steps);
    if estimate > limits.session_s {
        return Some(format!(
            "the plan may take up to {} min, and the listener ends a session after {} min (its \
             --max-session)",
            estimate.div_ceil(60),
            limits.session_s / 60
        ));
    }
    None
}

/// Whether the plan goes on after a step ended so. A failed stream does
/// not stop the next (its figures are still worth having); anything
/// else that did not pass does, since what follows depends on it.
pub fn go_on(step: &StepSpec, outcome: Outcome) -> bool {
    match outcome {
        Outcome::Pass => true,
        Outcome::Fail | Outcome::Invalid => matches!(step, StepSpec::Stream(_)),
        Outcome::Stopped | Outcome::NotRun => false,
    }
}

// ------------------------------------------------------------------ hello

/// The hello step: it passes once both sides have said who they are; a
/// link that is not known to be wired is a warning.
pub fn hello_step(this: &Side, peer: &Side) -> StepReport {
    let mut step = StepReport::new("hello", "hello");
    step.outcome = Outcome::Pass;
    for (who, side) in [("A", this), ("B", peer)] {
        if side.link != "wired" {
            step.warnings.push(format!(
                "{who}'s interface is not known to be wired (it reads {}): AES67 over Wi-Fi, \
                 a tunnel or a virtual link stalls, and PTP will not serve there",
                side.link
            ));
        }
    }
    step.figures = vec![
        Figure::new(
            "protocol",
            "control protocol version",
            crate::wire::PROTOCOL_VERSION,
            "",
        ),
        Figure::new("a_os", "A's system", &this.os, ""),
        Figure::new("b_os", "B's system", &peer.os, ""),
        Figure::new("a_version", "A's paradiso-bench", &this.crate_version, ""),
        Figure::new("b_version", "B's paradiso-bench", &peer.crate_version, ""),
        Figure::new("a_link", "A's link", &this.link, ""),
        Figure::new("b_link", "B's link", &peer.link, ""),
        Figure::new("a_may_serve", "A may serve PTP", yes(this.serve), ""),
        Figure::new("b_may_serve", "B may serve PTP", yes(peer.serve), ""),
    ];
    step
}

fn yes(flag: bool) -> &'static str {
    if flag {
        "yes"
    } else {
        "no"
    }
}

// -------------------------------------------------------------------- ptp

/// How well the two sides' PTP times agree, from timestamped exchanges
/// over the control channel: A stamps `t1` and sends, B stamps `t2` on
/// its clock, A stamps `t3` when the answer is back. B's time less A's is
/// `t2 - (t1 + t3) / 2`, give or take half the round trip, whatever the
/// way the trip divides. The exchange with the shortest round trip is
/// kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agreement {
    /// B's PTP time less A's.
    pub offset_ns: i64,
    /// Half the round trip of the exchange used: the most the true
    /// difference can be from `offset_ns`.
    pub bound_ns: i64,
    pub exchanges: u32,
}

impl Agreement {
    /// The best of the exchanges `(t1, t2, t3)`.
    pub fn from_exchanges(exchanges: &[(i64, i64, i64)]) -> Option<Agreement> {
        let (t1, t2, t3) = exchanges
            .iter()
            .copied()
            .filter(|(t1, _, t3)| t3 >= t1)
            .min_by_key(|(t1, _, t3)| t3 - t1)?;
        Some(Agreement {
            offset_ns: t2 - (t1 + (t3 - t1) / 2),
            bound_ns: (t3 - t1 + 1) / 2,
            exchanges: exchanges.len() as u32,
        })
    }

    /// The two agree within this: the offset found plus its bound.
    pub fn within_ns(&self) -> i64 {
        self.offset_ns.abs() + self.bound_ns
    }
}

fn us(ns: i64) -> String {
    format!("{:.1}", ns as f64 / 1e3)
}

fn opt_us(ns: Option<i64>) -> String {
    ns.map_or("n/a".into(), us)
}

/// Clocks shown to be further apart than this fail the ptp step: 1 ms.
pub const AGREEMENT_LIMIT_NS: i64 = 1_000_000;

/// Adds each side's PTP events over a step to its figures: the counts,
/// and the largest step and slew if any. During a stream, a lost master,
/// a step or a slew is also a warning (in the ptp step, finding a master
/// and locking are what is expected).
pub fn add_events(step: &mut StepReport, a: &EventFigures, b: &EventFigures, stream: bool) {
    for (who, key, events) in [("A", "a", a), ("B", "b", b)] {
        step.figures.push(Figure::new(
            &format!("{key}_ptp_events"),
            &format!("{who}'s PTP events"),
            events.words(),
            "",
        ));
        step.figures.push(Figure::new(
            &format!("{key}_resumed"),
            &format!("{who} resumed after a sleep"),
            events.resumed,
            "",
        ));
        if events.resumed > 0 {
            invalid(
                step,
                format!(
                    "{who} slept during this step ({} time(s), the longest {}): what it measured \
                     is the sleep, not the network; run the step again with sleep prevented",
                    events.resumed,
                    events.longest_sleep_ns.map_or("?".into(), slept_text)
                ),
            );
        }
        if let Some(by) = events.largest_step_ns {
            step.figures.push(Figure::new(
                &format!("{key}_ptp_largest_step_us"),
                &format!("{who}'s largest step"),
                us(by),
                "us",
            ));
        }
        if let Some(by) = events.largest_slew_ns {
            step.figures.push(Figure::new(
                &format!("{key}_ptp_largest_slew_us"),
                &format!("{who}'s largest slew"),
                us(by),
                "us",
            ));
        }
        if !stream {
            continue;
        }
        if events.master_lost > 0 {
            step.warnings.push(format!(
                "{who}'s PTP clock lost its master {} time(s) during the stream",
                events.master_lost
            ));
        }
        if events.stepped > 0 {
            step.warnings.push(format!(
                "{who}'s PTP time stepped {} time(s) during the stream (largest {} us)",
                events.stepped,
                events.largest_step_ns.map_or("?".into(), us)
            ));
        }
        if events.slewed > 0 {
            step.warnings.push(format!(
                "{who}'s PTP time slewed {} time(s) during the stream",
                events.slewed
            ));
        }
        if events.served > 0 || events.stopped_serving > 0 {
            step.warnings.push(format!(
                "{who}'s PTP clock took over or stopped serving during the stream ({})",
                events.words()
            ));
        }
    }
}

/// Marks a step INVALID, with why, unless it stopped or did not run.
fn invalid(step: &mut StepReport, why: String) {
    if matches!(step.outcome, Outcome::Stopped | Outcome::NotRun) {
        return;
    }
    step.outcome = Outcome::Invalid;
    step.reasons.push(why);
}

/// A length of time in seconds, to 0.1 s.
fn slept_text(ns: i64) -> String {
    format!("{:.1} s", ns as f64 / 1e9)
}

/// The ptp step: PASS when both are locked to the same grandmaster;
/// STOPPED when either has no master (nothing after it can run).
pub fn ptp_step(a: &PtpFigures, b: &PtpFigures, agreement: Option<Agreement>) -> StepReport {
    let mut step = StepReport::new("ptp", "ptp");
    step.outcome = Outcome::Pass;
    for (who, side) in [("A", a), ("B", b)] {
        if let Some(error) = &side.error {
            step.outcome = Outcome::Stopped;
            step.reasons
                .push(format!("{who}'s PTP clock could not start: {error}"));
        } else if !side.locked {
            step.outcome = Outcome::Stopped;
            step.reasons.push(format!(
                "{who} heard no PTP master in {PTP_LOCK_S} s{}",
                match (&side.not_serving, side.role.as_str()) {
                    (_, "follower") => " (it found one but did not lock)".to_string(),
                    (Some(why), _) => format!(
                        ", and does not serve itself: {why}. On a network with no master, \
                         --allow-serve on both sides lets one serve as a clock of last resort"
                    ),
                    (None, _) => String::new(),
                }
            ));
            step.reasons
                .push(format!("{who}'s PTP receiver: {}", side.rx_summary()));
        }
    }
    if step.outcome == Outcome::Pass {
        if a.grandmaster != b.grandmaster {
            step.outcome = Outcome::Fail;
            step.reasons.push(format!(
                "the two follow different grandmasters (A {}, B {}): streams between them \
                 would drift",
                crate::wire::opt(a.grandmaster),
                crate::wire::opt(b.grandmaster)
            ));
        }
        if a.domain != b.domain {
            step.outcome = Outcome::Fail;
            step.reasons.push(format!(
                "the two are on different PTP domains ({} and {})",
                a.domain, b.domain
            ));
        }
    }
    if let Some(agreement) = agreement.filter(|_| step.outcome == Outcome::Pass) {
        // Apart by at least this much, however the round trip divided.
        let apart = agreement.offset_ns.abs() - agreement.bound_ns;
        if apart > AGREEMENT_LIMIT_NS {
            step.outcome = Outcome::Fail;
            step.reasons.push(format!(
                "A's and B's PTP times are at least {:.2} ms apart (measured {:.3} ms, give or \
                 take {:.3} ms): they do not keep one time",
                apart as f64 / 1e6,
                agreement.offset_ns as f64 / 1e6,
                agreement.bound_ns as f64 / 1e6
            ));
        }
        if agreement.bound_ns > AGREEMENT_LIMIT_NS {
            step.warnings.push(format!(
                "the time comparison over the control channel is too coarse to check the clocks \
                 to 1 ms (give or take {:.3} ms: the TCP round trip was long)",
                agreement.bound_ns as f64 / 1e6
            ));
        }
    }
    for (who, side) in [("A", a), ("B", b)] {
        if side.role == "master" {
            step.warnings.push(format!(
                "{who} serves the clock itself, as a clock of last resort (--allow-serve): \
                 no other master was heard"
            ));
        }
    }
    let mut figures = Vec::new();
    for (who, key, side) in [("A", "a", a), ("B", "b", b)] {
        let f = |name: &str| format!("{key}_{name}");
        figures.extend([
            Figure::new(&f("locked"), &format!("{who} locked"), yes(side.locked), ""),
            Figure::new(&f("role"), &format!("{who}'s role"), &side.role, ""),
            Figure::new(
                &f("grandmaster"),
                &format!("{who}'s grandmaster"),
                crate::wire::opt(side.grandmaster),
                "",
            ),
            Figure::new(&f("domain"), &format!("{who}'s domain"), side.domain, ""),
            Figure::new(
                &f("path_delay_us"),
                &format!("{who}'s path delay"),
                opt_us(side.path_delay_ns),
                "us",
            ),
            Figure::new(
                &f("jitter_us"),
                &format!("{who}'s jitter"),
                us(side.jitter_ns as i64),
                "us",
            ),
            Figure::new(
                &f("drift_ppm"),
                &format!("{who}'s drift"),
                format!("{:+.3}", side.drift_ppb as f64 / 1e3),
                "ppm",
            ),
            Figure::new(
                &f("time_to_lock_s"),
                &format!("{who}'s time to lock"),
                side.lock_ms
                    .map_or("n/a".into(), |ms| format!("{:.1}", ms as f64 / 1e3)),
                "s",
            ),
            Figure::new(
                &f("kernel_stamps"),
                &format!("{who}'s arrivals stamped by the kernel"),
                yes(side.kernel_stamps),
                "",
            ),
            Figure::new(
                &f("ptp_received"),
                &format!("{who}'s PTP messages received"),
                side.rx_received,
                "",
            ),
            Figure::new(
                &f("ptp_off_link"),
                &format!("{who}'s PTP messages discarded off-link (arrival interface)"),
                side.rx_off_link,
                "",
            ),
            Figure::new(
                &f("ptp_unchecked"),
                &format!("{who}'s PTP arrivals not checked for interface"),
                side.rx_unchecked,
                "",
            ),
            Figure::new(
                &f("ptp_other_discards"),
                &format!("{who}'s other PTP discards"),
                side.rx_other_discards(),
                "",
            ),
            Figure::new(
                &f("ptp_other_discards_by_reason"),
                "  by reason",
                side.rx_other_by_reason(),
                "",
            ),
            Figure::new(
                &f("ptp_announces"),
                &format!("{who}'s PTP announces heard"),
                side.rx_announces,
                "",
            ),
            Figure::new(
                &f("ptp_accepted"),
                &format!("{who}'s PTP messages accepted by the receivers"),
                side.rx_accepted,
                "",
            ),
            Figure::new(
                &f("ptp_syncs"),
                &format!("{who}'s PTP syncs heard"),
                side.rx_syncs,
                "",
            ),
            Figure::new(
                &f("ptp_follow_ups"),
                &format!("{who}'s PTP follow-ups heard"),
                side.rx_follow_ups,
                "",
            ),
            Figure::new(
                &f("ptp_delay_resps"),
                &format!("{who}'s PTP delay responses heard"),
                side.rx_delay_resps,
                "",
            ),
            Figure::new(
                &f("ptp_own_announces"),
                &format!("{who}'s own announces heard back"),
                side.rx_own_announces,
                "",
            ),
            Figure::new(
                &f("ptp_arrival_ifindex"),
                &format!("{who}'s last PTP arrival interface index"),
                side.arrival_ifindex.map_or("n/a".into(), |i| i.to_string()),
                "",
            ),
            Figure::new(
                &f("ptp_expected_ifindex"),
                &format!("{who}'s expected interface index"),
                side.expected_ifindex
                    .map_or("n/a".into(), |i| i.to_string()),
                "",
            ),
            Figure::new(
                &f("ptp_follower_state"),
                &format!("{who}'s follower state"),
                &side.lock_state,
                "",
            ),
            Figure::new(
                &f("ptp_follower_syncs"),
                &format!("{who}'s follower's syncs measured"),
                side.sync_count,
                "",
            ),
            Figure::new(
                &f("ptp_follower_master"),
                &format!("{who}'s follower holds a master"),
                yes(side.has_master),
                "",
            ),
            Figure::new(
                &f("ptp_follower_announce"),
                &format!("{who}'s follower holds a master's announce"),
                yes(side.has_announce),
                "",
            ),
            Figure::new(
                &f("ptp_last_refusal"),
                &format!("{who}'s last PTP refusal"),
                side.last_refusal.as_deref().unwrap_or("none"),
                "",
            ),
        ]);
    }
    match agreement {
        Some(agreement) => figures.extend([
            Figure::new(
                "agreement_within_us",
                "A's and B's PTP times agree within",
                us(agreement.within_ns()),
                "us",
            ),
            Figure::new(
                "agreement_offset_us",
                "  B's time less A's, as measured",
                us(agreement.offset_ns),
                "us",
            ),
            Figure::new(
                "agreement_bound_us",
                "  give or take (half the best TCP round trip)",
                us(agreement.bound_ns),
                "us",
            ),
            Figure::new(
                "agreement_exchanges",
                "  exchanges over the control channel",
                agreement.exchanges,
                "",
            ),
        ]),
        None => figures.push(Figure::new(
            "agreement_within_us",
            "A's and B's PTP times agree within",
            "n/a",
            "",
        )),
    }
    step.figures = figures;
    step
}

// ----------------------------------------------------------------- stream

fn ms(frames: u64) -> String {
    format!("{:.1}", frames as f64 * 1000.0 / RATE as f64)
}

/// `frames` for a sentence: in milliseconds with the unit, or in frames
/// when there are some but too few to show in milliseconds (under
/// 0.05 ms, which [`ms`] gives as 0.0).
fn ms_text(frames: u64) -> String {
    let shown = ms(frames);
    if frames > 0 && shown == "0.0" {
        let s = if frames == 1 { "" } else { "s" };
        format!("{frames} frame{s}")
    } else {
        format!("{shown} ms")
    }
}

/// Words for what a slip of `offset` frames means.
fn slip_words(offset: i64) -> String {
    match offset {
        o if o % 48 == 0 && o < 0 => format!("audio {} packet(s) old: repeated", -o / 48),
        o if o % 48 == 0 => format!("audio {} packet(s) early: out of order", o / 48),
        o => format!("audio {o:+} sample(s) off"),
    }
}

/// The figures and the result of one stream: PASS only with every frame
/// sent arriving exactly (no wrong sample, none missing, so no silence a
/// player would have played after the stream began), the sender with no
/// failure or stall, and the two ends' packet counts agreeing (packets
/// sent = received, less duplicates, + lost).
pub fn stream_step(
    spec: &StepSpec,
    send: &SendFigures,
    recv: &RecvFigures,
    stopped: Option<String>,
) -> StepReport {
    let mut step = StepReport::new(spec.name(), spec.key());
    step.outcome = Outcome::Pass;
    fn fail(step: &mut StepReport, why: String) {
        if step.outcome == Outcome::Pass {
            step.outcome = Outcome::Fail;
        }
        step.reasons.push(why);
    }
    let complete = stopped.is_none();
    if let Some(why) = stopped {
        step.outcome = Outcome::Stopped;
        step.reasons.push(why);
        step.warnings.push(
            "the stream did not run to its end: the figures are what was measured until then, \
             and its frames and packets are not all accounted for"
                .into(),
        );
    }
    if recv.wrong > 0 {
        let mut kinds = Vec::new();
        if recv.corrupt > 0 {
            kinds.push(format!("{} corrupt", recv.corrupt));
        }
        if recv.slipped > 0 {
            kinds.push(format!(
                "{} shifted (mostly {})",
                recv.slipped,
                recv.slip_offset.map_or("?".into(), slip_words)
            ));
        }
        if recv.swapped > 0 {
            kinds.push(format!("{} with channels swapped", recv.swapped));
        }
        if recv.unclassified > 0 {
            kinds.push(format!("{} not looked into", recv.unclassified));
        }
        fail(
            &mut step,
            format!(
                "{} frames held wrong audio: {}",
                recv.wrong,
                kinds.join(", ")
            ),
        );
    }
    if !complete {
        step.figures = stream_figures(send, recv);
        return step;
    }
    if recv.missing > 0 {
        fail(
            &mut step,
            format!(
                "{} frames ({} ms) of the stream were not received in time: {} before the \
                 first frame received, {} after the last, the rest in {} gap(s)",
                recv.missing,
                ms(recv.missing),
                recv.head_missing,
                recv.tail_missing,
                recv.missing_runs
            ),
        );
    }
    if recv.silence_after_startup() > 0 {
        fail(
            &mut step,
            format!(
                "a player would have played {} ({} frames) of silence after the stream \
                 began: {} packets missing, {} packets late, {} playout jumped, {} sender \
                 restarted, {} held for the stream's description",
                ms_text(recv.silence_after_startup()),
                recv.silence_after_startup(),
                ms_text(recv.silent_missing),
                ms_text(recv.silent_late),
                ms_text(recv.silent_resync),
                ms_text(recv.silent_restart),
                ms_text(recv.silent_held)
            ),
        );
    }
    if recv.expected > 0 && recv.correct == 0 {
        let why = if recv.foreign > 0 {
            let (sender, receiver) = match spec {
                StepSpec::Stream(StreamSpec {
                    direction: Direction::BToA,
                    ..
                }) => ("B", "A"),
                _ => ("A", "B"),
            };
            format!(
                "no frame of the stream was received, but {} packets arrived on its group from \
                 another source address than {sender}'s: check that {sender} was given the \
                 --interface of the network {receiver} is on (its packets may leave by another \
                 interface or address)",
                recv.foreign
            )
        } else {
            "no frame of the stream was received".to_string()
        };
        fail(&mut step, why);
    }
    if recv.unaccounted != 0 {
        fail(
            &mut step,
            format!(
                "{} frames could not be placed in the window the sender reported",
                recv.unaccounted
            ),
        );
    }
    // Packets that fell in a gap while the receiver slept are its own
    // line: not lost, but the step measured the sleep.
    if recv.slept > 0 || recv.silent_sleep > 0 {
        invalid(
            &mut step,
            format!(
                "this side's machine slept during the stream: {} packets fell in the sleep \
                 (counted as slept, not lost) and a player held {} of silence until it \
                 checked the stream again; what was measured is the sleep, not the network: \
                 run the step again with sleep prevented",
                recv.slept,
                ms_text(recv.silent_sleep)
            ),
        );
    }
    let received = recv.packets.saturating_sub(recv.duplicates);
    let accounted = received + recv.lost + recv.slept;
    if send.sent != accounted {
        fail(
            &mut step,
            format!(
                "the two ends' packet counts do not agree: {} sent; {} received ({} \
                 duplicates left out) + {} counted lost + {} slept = {}, so {} {}",
                send.sent,
                received,
                recv.duplicates,
                recv.lost,
                recv.slept,
                accounted,
                send.sent.abs_diff(accounted),
                if send.sent > accounted {
                    "were lost where gaps could not show it (at the start or the end), or \
                     never arrived at all"
                } else {
                    "more arrived than were sent (another sender on the group?)"
                }
            ),
        );
    }
    if send.failed > 0 {
        fail(
            &mut step,
            format!("{} packets could not be handed to the network", send.failed),
        );
    }
    if send.resumes > 0 {
        invalid(
            &mut step,
            format!(
                "the sender's machine slept {} time(s) during the stream (it held {} packets \
                 back after it): what was measured is the sleep, not the network; run the step \
                 again with sleep prevented",
                send.resumes, send.held
            ),
        );
    }
    if send.resyncs > 0 {
        fail(
            &mut step,
            format!(
                "the sender stalled, or its clock stepped, {} time(s), and skipped audio",
                send.resyncs
            ),
        );
    }
    if recv.restarts > 0 {
        fail(
            &mut step,
            format!(
                "the receiver saw the sender restart {} time(s)",
                recv.restarts
            ),
        );
    }
    if let (Some(first), Some(end)) = (send.first, send.end) {
        let sent_frames = end.wrapping_sub(first) as u64;
        if recv.expected != 0 && recv.expected != sent_frames {
            fail(
                &mut step,
                format!(
                    "the receiver checked a window of {} frames, the sender sent {}",
                    recv.expected, sent_frames
                ),
            );
        }
    }
    if recv.timing == "stream" {
        step.warnings.push(
            "the receiver timed the stream from its packets, not PTP (no lock, or a noisy \
             one)"
                .into(),
        );
    }
    if send.sent > 0 {
        step.sender_realtime = Some(send.realtime);
    }
    if !send.realtime {
        step.warnings.push(
            "the sending thread was refused real-time scheduling: its timing is looser".into(),
        );
    }
    if recv.other_senders > 0 {
        step.warnings.push(format!(
            "{} packets from another sender on the same group were ignored",
            recv.other_senders
        ));
    }
    if let Some(failure) = &recv.failure {
        step.warnings.push(format!(
            "reading from the network failed at times: {failure}"
        ));
    }
    step.figures = stream_figures(send, recv);
    step
}

fn spread_figures(key: &str, label: &str, spread: Option<Spread>) -> Vec<Figure> {
    match spread {
        Some(s) => vec![
            Figure::new(
                &format!("{key}_min"),
                &format!("{label}, smallest"),
                s.min,
                "us",
            ),
            Figure::new(
                &format!("{key}_median"),
                &format!("{label}, median"),
                s.median,
                "us",
            ),
            Figure::new(
                &format!("{key}_p99"),
                &format!("{label}, 99th percentile"),
                s.p99,
                "us",
            ),
            Figure::new(
                &format!("{key}_max"),
                &format!("{label}, largest"),
                s.max,
                "us",
            ),
        ],
        None => vec![Figure::new(&format!("{key}_median"), label, "n/a", "")],
    }
}

fn stream_figures(send: &SendFigures, r: &RecvFigures) -> Vec<Figure> {
    let mut f = vec![
        Figure::new(
            "frames_expected",
            "frames sent (the window checked)",
            r.expected,
            "",
        ),
        Figure::new("frames_correct", "frames delivered exactly", r.correct, ""),
        Figure::new("frames_wrong", "frames wrong", r.wrong, ""),
    ];
    if r.wrong > 0 {
        f.extend([
            Figure::new("wrong_corrupt", "  corrupt", r.corrupt, ""),
            Figure::new("wrong_shifted", "  shifted in time", r.slipped, ""),
            Figure::new(
                "wrong_shift_frames",
                "  most common shift",
                crate::wire::opt(r.slip_offset),
                "frames",
            ),
            Figure::new("wrong_swapped", "  channels swapped", r.swapped, ""),
            Figure::new(
                "wrong_at",
                "  first wrong (RTP timestamp/channel)",
                crate::wire::list(&r.wrong_at, |(t, c)| format!("{t}/{c}")),
                "",
            ),
        ]);
    }
    f.extend([
        Figure::new("frames_missing", "frames missing (silence)", r.missing, ""),
        Figure::new(
            "missing_head",
            "  before the first received",
            r.head_missing,
            "",
        ),
        Figure::new(
            "missing_tail",
            "  after the last received",
            r.tail_missing,
            "",
        ),
        Figure::new("missing_gaps", "  gaps", r.missing_runs, ""),
        Figure::new(
            "missing_longest_ms",
            "  longest gap",
            ms(r.longest_missing),
            "ms",
        ),
    ]);
    if !r.missing_at.is_empty() {
        f.push(Figure::new(
            "missing_at",
            "  first gaps (RTP timestamp/frames)",
            crate::wire::list(&r.missing_at, |(t, n)| format!("{t}/{n}")),
            "",
        ));
    }
    f.extend([
        Figure::new(
            "played_startup_silence_ms",
            "a player's silence before the stream began",
            ms(r.startup_silence),
            "ms",
        ),
        Figure::new(
            "played_silence_ms",
            "a player's silence after it began",
            ms(r.silence_after_startup()),
            "ms",
        ),
        Figure::new(
            "played_silence_missing_ms",
            "  packets missing",
            ms(r.silent_missing),
            "ms",
        ),
        Figure::new(
            "played_silence_late_ms",
            "  packets late",
            ms(r.silent_late),
            "ms",
        ),
        Figure::new(
            "played_silence_resync_ms",
            "  playout jumped",
            ms(r.silent_resync),
            "ms",
        ),
        Figure::new(
            "played_silence_restart_ms",
            "  sender restarted",
            ms(r.silent_restart),
            "ms",
        ),
        Figure::new(
            "played_silence_held_ms",
            "  held for the stream's description",
            ms(r.silent_held),
            "ms",
        ),
        Figure::new(
            "played_silence_sleep_ms",
            "a player's silence after this side slept (not counted above)",
            ms(r.silent_sleep),
            "ms",
        ),
        Figure::new(
            "dropouts",
            &format!("dropouts of {} ms or more", ms(r.long_threshold)),
            r.long_runs,
            "",
        ),
        Figure::new(
            "dropout_lengths_ms",
            "  their lengths",
            crate::wire::list(&r.long_lengths, |n| ms(*n)),
            "ms",
        ),
        Figure::new(
            "arrived_after_played",
            "frames that came after they were played",
            r.arrived_late,
            "",
        ),
        Figure::new("packets_sent", "packets sent", send.sent, ""),
        Figure::new("packets_received", "packets received", r.packets, ""),
        Figure::new("packets_lost", "packets lost", r.lost, ""),
        Figure::new(
            "packets_slept",
            "packets missed while this side slept (not lost)",
            r.slept,
            "",
        ),
        Figure::new("packets_late", "packets late (kept)", r.late, ""),
        Figure::new(
            "packets_too_late",
            "packets too late to keep",
            r.too_late,
            "",
        ),
        Figure::new("packets_duplicate", "packets duplicated", r.duplicates, ""),
        Figure::new("packets_reordered", "packets out of order", r.reordered, ""),
        Figure::new("sender_restarts", "sender restarts seen", r.restarts, ""),
        Figure::new(
            "foreign_packets",
            "foreign packets ignored (not from the peer's address)",
            r.foreign,
            "",
        ),
        Figure::new(
            "send_failures",
            "packets the network would not take",
            send.failed,
            "",
        ),
        Figure::new(
            "send_resyncs",
            "sender stalls (audio skipped)",
            send.resyncs,
            "",
        ),
    ]);
    f.extend(spread_figures(
        "arrival_us",
        "arrival after the packet's timestamp",
        r.arrival_us,
    ));
    f.push(Figure::new(
        "arrival_packets",
        "  packets timed",
        r.arrivals,
        "",
    ));
    f.extend(spread_figures(
        "send_late_us",
        "sender: packet left after its time",
        send.late_us,
    ));
    f.push(Figure::new(
        "send_late_over_1ms",
        "  packets more than 1 ms late",
        send.late_over_1ms,
        "",
    ));
    f.push(Figure::new(
        "timing",
        "receiver timed by",
        if r.timing.is_empty() {
            "n/a"
        } else {
            &r.timing
        },
        "",
    ));
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso::proto::ptp::ClockIdentity;

    #[test]
    fn a_silence_too_short_for_milliseconds_is_told_in_frames() {
        assert_eq!(ms_text(0), "0.0 ms");
        assert_eq!(ms_text(1), "1 frame");
        assert_eq!(ms_text(2), "2 frames");
        // 0.05 ms and up show in milliseconds.
        assert_eq!(ms_text(3), "0.1 ms");
        assert_eq!(ms_text(48), "1.0 ms");
    }

    fn spec() -> StepSpec {
        StepSpec::Stream(StreamSpec {
            direction: Direction::AToB,
            seconds: 30,
            channels: 2,
            soak: false,
        })
    }

    /// A clean 30 s stream, as both ends would report it.
    fn clean() -> (SendFigures, RecvFigures) {
        let send = SendFigures {
            sent: 30_000,
            first: Some(1_000),
            end: Some(1_000 + 1_440_000),
            late_us: Some(Spread::default()),
            realtime: true,
            ..SendFigures::default()
        };
        let recv = RecvFigures {
            timing: "ptp".into(),
            expected: 1_440_000,
            correct: 1_440_000,
            startup_silence: 480,
            long_threshold: 960,
            packets: 30_000,
            arrivals: 30_000,
            ..RecvFigures::default()
        };
        (send, recv)
    }

    #[test]
    fn the_plans_hold_the_steps_asked_for() {
        let quick = steps(PlanKind::Quick, &PlanOptions::default());
        let names: Vec<String> = quick.iter().map(StepSpec::name).collect();
        assert_eq!(
            names,
            [
                "hello",
                "ptp",
                "stream A->B, 2 channels, 30 s",
                "stream B->A, 2 channels, 30 s"
            ]
        );
        let standard = steps(PlanKind::Standard, &PlanOptions::default());
        let names: Vec<String> = standard.iter().map(StepSpec::name).collect();
        assert_eq!(
            names[2..],
            [
                "stream A->B, 2 channels, 10 min",
                "stream B->A, 2 channels, 10 min",
                "stream A->B, 8 channels, 2 min",
                "stream B->A, 8 channels, 2 min"
            ]
        );
        let soak = steps(PlanKind::Soak, &PlanOptions::default());
        assert_eq!(soak[..6], standard[..]);
        let names: Vec<String> = soak[6..].iter().map(StepSpec::name).collect();
        assert_eq!(
            names,
            [
                "soak: stream A->B, 2 channels, 1 h",
                "soak: stream B->A, 2 channels, 1 h"
            ]
        );
        // A soak is held to 24 h, and short streams can be asked for.
        let long = steps(
            PlanKind::Soak,
            &PlanOptions {
                stream_seconds: Some(3),
                soak_minutes: 100_000,
            },
        );
        assert!(matches!(long[2], StepSpec::Stream(s) if s.seconds == 3));
        assert!(matches!(long[7], StepSpec::Stream(s) if s.seconds == 86_400 && s.soak));
        assert_eq!(long[7].key(), "soak_stream_b_to_a_2ch");
    }

    #[test]
    fn a_failed_stream_lets_the_plan_go_on_and_nothing_else_does() {
        assert!(go_on(&spec(), Outcome::Pass));
        assert!(go_on(&spec(), Outcome::Fail));
        assert!(!go_on(&spec(), Outcome::Stopped));
        assert!(go_on(&StepSpec::Ptp, Outcome::Pass));
        assert!(!go_on(&StepSpec::Ptp, Outcome::Fail));
        assert!(!go_on(&StepSpec::Ptp, Outcome::Stopped));
        assert!(!go_on(&StepSpec::Hello, Outcome::Fail));
    }

    /// Whether the sending thread had real-time scheduling is a flag of
    /// the step, not only words in a warning, so that a test checking it
    /// cannot be passed by rewording the warning.
    #[test]
    fn a_stream_step_says_whether_its_sender_was_real_time() {
        let (mut send, recv) = clean();
        assert_eq!(
            stream_step(&spec(), &send, &recv, None).sender_realtime,
            Some(true)
        );
        send.realtime = false;
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.sender_realtime, Some(false));
        assert!(!step.warnings.is_empty());
        // Nothing sent: nothing known.
        send.sent = 0;
        assert_eq!(
            stream_step(&spec(), &send, &recv, None).sender_realtime,
            None
        );
    }

    #[test]
    fn a_clean_stream_passes() {
        let (send, recv) = clean();
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.outcome, Outcome::Pass, "{:?}", step.reasons);
        assert!(step.reasons.is_empty());
        let text = |key: &str| {
            step.figures
                .iter()
                .find(|f| f.key == key)
                .map(|f| f.value.clone())
        };
        assert_eq!(text("frames_correct").as_deref(), Some("1440000"));
        assert_eq!(text("played_startup_silence_ms").as_deref(), Some("10.0"));
        assert_eq!(text("packets_sent").as_deref(), Some("30000"));
        // A clean stream shows no breakdown of wrong frames.
        assert_eq!(text("wrong_corrupt"), None);
    }

    #[test]
    fn each_fault_fails_the_stream_and_says_why() {
        type Fault = fn(&mut SendFigures, &mut RecvFigures);
        let faults: [(&str, Fault); 9] = [
            ("wrong audio", |_, r| {
                r.wrong = 1;
                r.corrupt = 1;
                r.correct -= 1;
            }),
            ("not received in time", |_, r| {
                r.missing = 48;
                r.correct -= 48;
                r.missing_runs = 1;
            }),
            ("silence after the stream began", |_, r| r.silent_late = 48),
            ("do not agree", |s, _| s.sent += 1),
            ("handed to the network", |s, _| s.failed = 1),
            ("stalled", |s, _| s.resyncs = 1),
            ("restart", |_, r| r.restarts = 1),
            ("could not be placed", |_, r| r.unaccounted = 5),
            ("no frame", |_, r| {
                r.correct = 0;
                r.missing = r.expected;
            }),
        ];
        for (words, fault) in faults {
            let (mut send, mut recv) = clean();
            fault(&mut send, &mut recv);
            let step = stream_step(&spec(), &send, &recv, None);
            assert_eq!(step.outcome, Outcome::Fail, "{words}");
            assert!(
                step.reasons.iter().any(|r| r.contains(words)),
                "{words}: {:?}",
                step.reasons
            );
        }
    }

    #[test]
    fn nothing_received_but_foreign_packets_says_what_to_check() {
        let (send, mut recv) = clean();
        recv.correct = 0;
        recv.missing = recv.expected;
        recv.packets = 0;
        recv.foreign = 2_990;
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.outcome, Outcome::Fail);
        let why = step
            .reasons
            .iter()
            .find(|r| r.contains("no frame"))
            .expect("no frame named");
        assert!(why.contains("2990 packets"), "{why}");
        assert!(why.contains("another source address"), "{why}");
        assert!(why.contains("--interface") && why.contains("A"), "{why}");
        // Without foreign packets, the plain reason.
        recv.foreign = 0;
        let step = stream_step(&spec(), &send, &recv, None);
        assert!(step
            .reasons
            .iter()
            .any(|r| r == "no frame of the stream was received"));
    }

    #[test]
    fn no_message_has_a_run_of_spaces() {
        // A string broken over lines without its `\` keeps the next
        // line's indent: a run of spaces after the first word.
        let run = " ".repeat(3);
        for (n, line) in include_str!("plan.rs").lines().enumerate() {
            assert!(
                !line.trim_start().contains(&run),
                "plan.rs line {}: {line}",
                n + 1
            );
        }
    }

    #[test]
    fn a_lost_packet_is_named_with_its_cause_and_the_counts_still_agree() {
        let (mut send, mut recv) = clean();
        send.sent = 30_000;
        recv.packets = 29_999;
        recv.lost = 1;
        recv.missing = 48;
        recv.correct -= 48;
        recv.missing_runs = 1;
        recv.silent_missing = 48;
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.outcome, Outcome::Fail);
        assert_eq!(step.reasons.len(), 2, "{:?}", step.reasons);
        assert!(step.reasons[0].contains("48 frames (1.0 ms)"));
        assert!(step.reasons[1].contains("1.0 ms packets missing"));
        // Duplicates are not counted twice.
        let (send, mut recv) = clean();
        recv.packets += 3;
        recv.duplicates = 3;
        assert_eq!(
            stream_step(&spec(), &send, &recv, None).outcome,
            Outcome::Pass
        );
    }

    #[test]
    fn packets_missed_while_the_receiver_slept_make_the_step_invalid_not_lost() {
        // 2 s asleep: 1000 packets the receiver counted as slept, and the
        // silence a player held until checked again.
        let (mut send, mut recv) = clean();
        send.sent = 30_000;
        recv.packets = 29_000;
        recv.slept = 1_000;
        recv.missing = 48_000;
        recv.correct -= 48_000;
        recv.missing_runs = 1;
        recv.silent_sleep = 52_800;
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.outcome, Outcome::Invalid, "{:?}", step.reasons);
        assert!(
            step.reasons
                .iter()
                .any(|r| r.contains("this side's machine slept")
                    && r.contains("1000 packets")
                    && r.contains("1100.0 ms")),
            "{:?}",
            step.reasons
        );
        // The slept packets close the count: no disagreement, no loss.
        assert!(
            !step.reasons.iter().any(|r| r.contains("do not agree")),
            "{:?}",
            step.reasons
        );
        assert!(
            !step.reasons.iter().any(|r| r.contains("would have played")),
            "{:?}",
            step.reasons
        );
        let figure = |key: &str| {
            step.figures
                .iter()
                .find(|f| f.key == key)
                .map(|f| f.value.clone())
        };
        assert_eq!(figure("packets_lost").as_deref(), Some("0"));
        assert_eq!(figure("packets_slept").as_deref(), Some("1000"));
        assert_eq!(figure("played_silence_sleep_ms").as_deref(), Some("1100.0"));
        // Silence held for the description is the stream's fault: a FAIL.
        let (send, mut recv) = clean();
        recv.silent_held = 4_800;
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.outcome, Outcome::Fail);
        assert!(
            step.reasons
                .iter()
                .any(|r| r.contains("100.0 ms held for the stream's description")),
            "{:?}",
            step.reasons
        );
    }

    #[test]
    fn a_repeated_packet_is_described() {
        let (send, mut recv) = clean();
        recv.wrong = 48;
        recv.slipped = 48;
        recv.slip_offset = Some(-48);
        recv.correct -= 48;
        let step = stream_step(&spec(), &send, &recv, None);
        assert!(
            step.reasons[0].contains("1 packet(s) old: repeated"),
            "{:?}",
            step.reasons
        );
    }

    #[test]
    fn a_stopped_stream_keeps_what_was_measured() {
        let (send, recv) = clean();
        let (send, mut recv) = (send, recv);
        recv.missing = 4_800; // the end not yet read
        let step = stream_step(&spec(), &send, &recv, Some("the peer went away".into()));
        assert_eq!(step.outcome, Outcome::Stopped);
        assert_eq!(step.reasons, ["the peer went away"]);
        assert!(step.warnings[0].contains("did not run to its end"));
        assert!(!step.figures.is_empty());
        // Wrong audio is still said, and the step still stopped.
        recv.wrong = 1;
        recv.corrupt = 1;
        let step = stream_step(&spec(), &send, &recv, Some("interrupted".into()));
        assert_eq!(step.outcome, Outcome::Stopped);
        assert_eq!(step.reasons.len(), 2);
    }

    fn locked(gm: u8, role: &str) -> PtpFigures {
        PtpFigures {
            locked: true,
            role: role.into(),
            grandmaster: Some(ClockIdentity([gm; 8])),
            lock_ms: Some(2_500),
            ..PtpFigures::default()
        }
    }

    #[test]
    fn ptp_passes_on_one_grandmaster_and_stops_without_one() {
        let agreement = Agreement::from_exchanges(&[
            (1_000, 1_900, 2_000),
            (10_000, 10_200, 10_200),
            (20_000, 20_000, 19_000), // went backwards: ignored
        ]);
        assert_eq!(
            agreement,
            Some(Agreement {
                offset_ns: 100,
                bound_ns: 100,
                exchanges: 3
            })
        );
        assert_eq!(agreement.unwrap().within_ns(), 200);

        let step = ptp_step(&locked(1, "follower"), &locked(1, "follower"), agreement);
        assert_eq!(step.outcome, Outcome::Pass, "{:?}", step.reasons);
        assert!(step.text_has("A's and B's PTP times agree within: 0.2 us"));

        let step = ptp_step(&locked(1, "follower"), &locked(2, "follower"), agreement);
        assert_eq!(step.outcome, Outcome::Fail);
        assert!(step.reasons[0].contains("different grandmasters"));

        let mut alone = PtpFigures {
            role: "listening".into(),
            not_serving: Some("--allow-serve not given".into()),
            ..PtpFigures::default()
        };
        let step = ptp_step(&locked(1, "follower"), &alone, None);
        assert_eq!(step.outcome, Outcome::Stopped);
        assert!(step.reasons[0].starts_with("B heard no PTP master in 30 s"));
        assert!(step.reasons[0].contains("--allow-serve on both sides"));

        alone.error = Some("PTP needs UDP ports 319 and 320".into());
        let step = ptp_step(&alone, &locked(1, "master"), None);
        assert_eq!(step.outcome, Outcome::Stopped);
        assert!(step.reasons[0].contains("could not start"));
        assert!(step.warnings[0].contains("B serves the clock itself"));
    }

    #[test]
    fn clocks_that_provably_disagree_by_over_1_ms_fail_and_a_coarse_bound_warns() {
        let gm = |a: Agreement| ptp_step(&locked(1, "follower"), &locked(1, "master"), Some(a));
        let agreement = |offset_ns, bound_ns| Agreement {
            offset_ns,
            bound_ns,
            exchanges: 20,
        };
        // 1.5 ms off, give or take 0.2 ms: at least 1.3 ms apart.
        let step = gm(agreement(-1_500_000, 200_000));
        assert_eq!(step.outcome, Outcome::Fail);
        assert!(
            step.reasons[0].contains("at least 1.30 ms"),
            "{:?}",
            step.reasons
        );
        // 1.1 ms off, give or take 0.2 ms: maybe only 0.9 ms: no failure.
        let step = gm(agreement(1_100_000, 200_000));
        assert_eq!(step.outcome, Outcome::Pass, "{:?}", step.reasons);
        // A bound over 1 ms: too coarse to say; a warning.
        let step = gm(agreement(0, 1_200_000));
        assert_eq!(step.outcome, Outcome::Pass);
        assert!(
            step.warnings.iter().any(|w| w.contains("too coarse")),
            "{:?}",
            step.warnings
        );
        let step = gm(agreement(0, 1_000_000));
        assert!(!step.warnings.iter().any(|w| w.contains("too coarse")));
    }

    #[test]
    fn each_sides_ptp_events_are_reported_and_trouble_warned_of() {
        let mut step = StepReport::new("stream", "stream");
        let quiet = EventFigures::default();
        let troubled = EventFigures {
            master_lost: 1,
            locked: 1,
            stepped: 1,
            largest_step_ns: Some(-2_500_000),
            ..EventFigures::default()
        };
        add_events(&mut step, &quiet, &troubled, true);
        assert!(step.text_has("A's PTP events: none"));
        assert!(step.text_has("B's PTP events: 1 locked, 1 lost its master, 1 stepped"));
        assert!(step.text_has("B's largest step: -2500.0 us"));
        assert_eq!(step.warnings.len(), 2, "{:?}", step.warnings);
        assert!(step.warnings[0].contains("B's PTP clock lost its master 1 time(s)"));
        assert!(step.warnings[1].contains("B's PTP time stepped 1 time(s)"));
        // In the ptp step, following and locking are what is expected.
        let mut step = StepReport::new("ptp", "ptp");
        let start = EventFigures {
            followed: 1,
            locked: 1,
            ..EventFigures::default()
        };
        add_events(&mut step, &start, &start, false);
        assert!(step.warnings.is_empty());
    }

    #[test]
    fn a_machine_that_slept_makes_the_step_invalid_not_failed() {
        let slept = EventFigures {
            resumed: 1,
            stepped: 1,
            longest_sleep_ns: Some(42_000_000_000),
            ..EventFigures::default()
        };
        let quiet = EventFigures::default();
        // A stream that passed: INVALID, with the sleep as its own line.
        let (send, recv) = clean();
        let mut step = stream_step(&spec(), &send, &recv, None);
        add_events(&mut step, &slept, &quiet, true);
        assert_eq!(step.outcome, Outcome::Invalid);
        assert!(
            step.reasons
                .iter()
                .any(|r| r.contains("A slept during this step") && r.contains("42.0 s")),
            "{:?}",
            step.reasons
        );
        assert!(step.text_has("A resumed after a sleep: 1"));
        assert!(step.text_has("B resumed after a sleep: 0"));
        // One that failed too: still INVALID (what failed may be the sleep).
        let (mut send, recv) = clean();
        send.failed = 3;
        let mut step = stream_step(&spec(), &send, &recv, None);
        add_events(&mut step, &quiet, &slept, true);
        assert_eq!(step.outcome, Outcome::Invalid);
        assert!(step.reasons.iter().any(|r| r.contains("B slept")));
        // The ptp step likewise.
        let mut step = StepReport::new("ptp", "ptp");
        step.outcome = Outcome::Pass;
        add_events(&mut step, &slept, &quiet, false);
        assert_eq!(step.outcome, Outcome::Invalid);
        // The sender's own count of sleeps it acted on, even with no event
        // read: INVALID.
        let (mut send, recv) = clean();
        send.resumes = 1;
        send.held = 40;
        let step = stream_step(&spec(), &send, &recv, None);
        assert_eq!(step.outcome, Outcome::Invalid);
        assert!(step
            .reasons
            .iter()
            .any(|r| r.contains("the sender's machine slept")));
        // A stopped step stays stopped.
        let (send, recv) = clean();
        let mut step = stream_step(&spec(), &send, &recv, Some("interrupted".into()));
        add_events(&mut step, &slept, &quiet, true);
        assert_eq!(step.outcome, Outcome::Stopped);
        // An invalid stream does not stop the plan; an invalid ptp step does.
        assert!(go_on(&spec(), Outcome::Invalid));
        assert!(!go_on(&StepSpec::Ptp, Outcome::Invalid));
    }

    #[test]
    fn a_plan_longer_than_a_listener_without_a_token_allows_says_so_first() {
        let quick = steps(PlanKind::Quick, &PlanOptions::default());
        assert_eq!(open_limits_problem(&quick), None);
        let standard = steps(PlanKind::Standard, &PlanOptions::default());
        assert_eq!(open_limits_problem(&standard), None);
        let soak = steps(PlanKind::Soak, &PlanOptions::default());
        let why = open_limits_problem(&soak).unwrap();
        assert!(why.contains("--token on both sides"), "{why}");
        assert!(why.contains("60 min"), "{why}");
        // A stream over 15 min, even in a short plan.
        let long = steps(
            PlanKind::Quick,
            &PlanOptions {
                stream_seconds: Some(901),
                ..PlanOptions::default()
            },
        );
        assert!(open_limits_problem(&long).unwrap().contains("15 min"));
        // Against what a listener says it allows.
        let tight = crate::wire::Limits {
            stream_s: 900,
            session_s: 600,
        };
        assert!(limits_problem(&quick, &tight).is_none());
        assert!(limits_problem(&standard, &tight)
            .unwrap()
            .contains("--max-session"));
        assert!(estimated_seconds(&standard) > estimated_seconds(&quick));
    }

    #[test]
    fn hello_warns_of_a_link_not_known_to_be_wired() {
        let side = |link: &str| Side {
            os: "linux".into(),
            crate_version: "0.1.0".into(),
            link: link.into(),
            serve: false,
        };
        let step = hello_step(&side("wired"), &side("wired"));
        assert_eq!((step.outcome, step.warnings.len()), (Outcome::Pass, 0));
        let step = hello_step(&side("wired"), &side("wireless"));
        assert_eq!(step.outcome, Outcome::Pass);
        assert!(step.warnings[0].starts_with("B's interface is not known to be wired"));
    }

    impl StepReport {
        fn text_has(&self, line: &str) -> bool {
            self.figures
                .iter()
                .any(|f| format!("{}: {} {}", f.label, f.value, f.unit).trim_end() == line)
        }
    }
}
