// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `--rate-mismatch match` on the PipeWire cards (`receive --card`, `send
//! --card`; resampler-design §5): what is decided at start, the probe of
//! the forced rate and what follows it ([`Watch`]), and whether the card
//! drives PipeWire's graph ([`NotDriving`]). Pure: no PipeWire here, so
//! built and tested everywhere.

use paradiso_card_bridge::{MatchRefusal, RateMismatch};

use crate::card_report::refusal_words;

/// How long the graph has to move to a forced rate before the force is
/// taken as not taken (§5.4).
pub const MATCH_PROBE_NS: i64 = 2_000_000_000;

/// Consecutive cycle starts, while streaming, on which the card did not
/// drive PipeWire's graph before that is said (§5.5).
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
pub const NOT_DRIVING_RUN: u32 = 50;

/// How long a node made with the force has to start streaming before the
/// force is taken as not taken (PM ruling on review I3): a forced node
/// that has not run must not move the graph later, with no survey.
pub const START_DEADLINE_NS: i64 = 5_000_000_000;

/// What the probe of a forced rate saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeEvent {
    /// The graph runs at the stream's rate.
    Matched,
    /// The node did not stream within [`START_DEADLINE_NS`] of its
    /// creation: the force is taken as not taken.
    NotStarted,
    /// The graph did not move within [`MATCH_PROBE_NS`]: it runs at
    /// `graph` Hz.
    NotTaken { graph: u32 },
    /// After a match, the graph moved to `graph` Hz.
    Lost { graph: u32 },
    /// After a loss, the graph is back at the stream's rate.
    Regained,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeState {
    /// Forced; waiting for the graph, since its first reading.
    Probing {
        since: Option<i64>,
    },
    Matched,
    Lost,
    /// Not forced (the force was not taken, and the node made again
    /// without it): nothing more to see.
    Unforced,
}

/// The probe of a card made with `node.force-rate` (§5.4) and the match
/// that follows (§5.3), fed the graph's rate as the card reads it.
#[derive(Clone, Debug)]
pub struct MatchProbe {
    rate: u32,
    /// When the forced node was made, in local ns.
    made: i64,
    state: ProbeState,
}

impl MatchProbe {
    /// A probe for a card forced to `rate`, made at local time `made`.
    pub fn new(rate: u32, made: i64) -> MatchProbe {
        MatchProbe {
            rate,
            made,
            state: ProbeState::Probing { since: None },
        }
    }

    /// The graph's rate at local time `now` (0: not known yet): what
    /// changed, if anything. The probe's 2 s count from the first reading
    /// (the node streaming and cycling).
    pub fn see(&mut self, now: i64, graph: u32) -> Option<ProbeEvent> {
        if graph == 0 {
            // Not streamed yet: past the deadline, the force goes.
            let waiting = self.state == ProbeState::Probing { since: None };
            if waiting && now - self.made >= START_DEADLINE_NS {
                self.state = ProbeState::Unforced;
                return Some(ProbeEvent::NotStarted);
            }
            return None;
        }
        let at_rate = graph == self.rate;
        match self.state {
            ProbeState::Probing { since } => {
                let since = since.unwrap_or(now);
                if at_rate {
                    self.state = ProbeState::Matched;
                    Some(ProbeEvent::Matched)
                } else if now - since >= MATCH_PROBE_NS {
                    self.state = ProbeState::Unforced;
                    Some(ProbeEvent::NotTaken { graph })
                } else {
                    self.state = ProbeState::Probing { since: Some(since) };
                    None
                }
            }
            ProbeState::Matched if !at_rate => {
                self.state = ProbeState::Lost;
                Some(ProbeEvent::Lost { graph })
            }
            ProbeState::Lost if at_rate => {
                self.state = ProbeState::Matched;
                Some(ProbeEvent::Regained)
            }
            _ => None,
        }
    }

    /// Whether the graph runs at the stream's rate by the force now.
    pub fn matched(&self) -> bool {
        self.state == ProbeState::Matched
    }

    /// Whether a match was had and is lost now.
    pub fn lost(&self) -> bool {
        self.state == ProbeState::Lost
    }
}

/// Counts cycle starts on which the card was streaming and did not drive
/// PipeWire's graph (§5.5).
#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default)]
pub struct NotDriving {
    run: u32,
}

#[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
impl NotDriving {
    /// A cycle start: `streaming`, and whether the card drives the graph
    /// (`pw_stream_is_driving`). True once, when the run reaches
    /// [`NOT_DRIVING_RUN`]; a cycle that drives restarts the run. A cycle
    /// while not streaming changes nothing.
    pub fn cycle(&mut self, streaming: bool, driving: bool) -> bool {
        if !streaming {
            return false;
        }
        if driving {
            self.run = 0;
            return false;
        }
        self.run = self.run.saturating_add(1);
        self.run == NOT_DRIVING_RUN
    }

    /// Whether the card is not driving now (the run reached its length).
    pub fn now(&self) -> bool {
        self.run >= NOT_DRIVING_RUN
    }
}

/// What the command is to do after a reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Print this line.
    Say(String),
    /// Make the card again, without the force (and say so).
    Remake,
}

/// A card under `--rate-mismatch match` while it runs: the probe, the
/// card made again once if the force was not taken, and the words.
#[derive(Clone, Debug)]
pub struct Watch {
    rate: u32,
    probe: Option<MatchProbe>,
    remakes: u64,
    /// Whether the graph moved to the card's rate at some time.
    moved: bool,
    /// Times the card was found not driving PipeWire's graph (§5.5).
    not_driving: u64,
}

impl Watch {
    /// A card at `rate`, made with the force (`forced`) or not, at local
    /// time `made`.
    pub fn new(rate: u32, forced: bool, made: i64) -> Watch {
        Watch {
            rate,
            probe: forced.then(|| MatchProbe::new(rate, made)),
            remakes: 0,
            moved: false,
            not_driving: 0,
        }
    }

    /// The graph's rate at `now`, as the card reads it (0: not known).
    pub fn see(&mut self, now: i64, graph: u32) -> Vec<Act> {
        let rate = self.rate;
        let Some(event) = self.probe.as_mut().and_then(|probe| probe.see(now, graph)) else {
            return Vec::new();
        };
        match event {
            ProbeEvent::Matched => {
                self.moved = true;
                vec![Act::Say(format!(
                    "PipeWire's graph moved to {rate} Hz to match the stream: nothing is \
                     resampled."
                ))]
            }
            ProbeEvent::NotTaken { .. } => {
                // Made again without the force, once: nothing more to probe.
                self.probe = None;
                self.remakes += 1;
                vec![
                    Act::Say(format!(
                        "PipeWire did not move to {rate} Hz within {} s; the card was made \
                         again without the force (a short gap).",
                        MATCH_PROBE_NS / 1_000_000_000
                    )),
                    Act::Remake,
                ]
            }
            ProbeEvent::NotStarted => {
                self.probe = None;
                self.remakes += 1;
                vec![
                    Act::Say(format!(
                        "PipeWire did not start the card within {} s, so the force was not \
                         taken; the card was made again without the force (a short gap).",
                        START_DEADLINE_NS / 1_000_000_000
                    )),
                    Act::Remake,
                ]
            }
            ProbeEvent::Lost { graph } => vec![Act::Say(format!(
                "match lost: PipeWire's graph moved to {graph} Hz (another program forced \
                 it); PipeWire converts."
            ))],
            ProbeEvent::Regained => vec![Act::Say(format!(
                "match regained: PipeWire's graph is back at {rate} Hz."
            ))],
        }
    }

    /// Times the card was made again without the force.
    pub fn remakes(&self) -> u64 {
        self.remakes
    }

    /// Whether the card is forced now (the node carries the force).
    #[cfg(test)]
    pub fn forced(&self) -> bool {
        self.probe.is_some()
    }

    /// What to say at the end: [`RESTORE_WORDS`], if the graph moved.
    pub fn at_end(&self) -> Option<&'static str> {
        self.moved.then_some(RESTORE_WORDS)
    }

    /// The status line's word for how the card meets the graph, given
    /// `plain` ([`crate::card::GraphRate::short`]) and whether the card
    /// is not driving: `matched`, `match lost` and `not driving` (§6.3).
    pub fn short(&self, plain: &'static str, not_driving: bool) -> &'static str {
        if not_driving {
            return "not driving";
        }
        match self.probe.as_ref() {
            Some(probe) if probe.matched() => "matched",
            Some(probe) if probe.lost() => "match lost",
            _ => plain,
        }
    }
}

/// Words for a card that does not drive PipeWire's graph (§5.5).
pub const NOT_DRIVING_WORDS: &str = "the card is not driving PipeWire's graph (another \
     device's clock times it): its drift shows as dropped and padded blocks";

/// Said at the end of a run in which the card forced the graph's rate
/// (§5.6).
pub const RESTORE_WORDS: &str = "PipeWire may return to its own rate once nothing is playing.";

/// What the start of a PipeWire card decides under `mismatch`, given the
/// survey's judgement (none under keep): the rate to force, and what to
/// say.
pub fn start_plan(
    mismatch: RateMismatch,
    rate: u32,
    judged: Option<Result<Result<Vec<String>, MatchRefusal>, String>>,
) -> (Option<u32>, Vec<String>) {
    if mismatch != RateMismatch::Match {
        return (None, Vec::new());
    }
    let not_moved = |why: String| {
        format!(
            "--rate-mismatch match: PipeWire's graph was not moved to {rate} Hz: {why}. \
             PipeWire converts, as under keep."
        )
    };
    match judged {
        Some(Ok(Ok(overridden))) if overridden.is_empty() => (Some(rate), Vec::new()),
        Some(Ok(Ok(overridden))) => (
            Some(rate),
            vec![format!(
                "--force-shared-rate: PipeWire's graph is moved to {rate} Hz although other \
                 programs use it ({}).",
                overridden.join(", ")
            )],
        ),
        Some(Ok(Err(why))) => (None, vec![not_moved(refusal_words(&why, rate))]),
        Some(Err(error)) => (
            None,
            vec![not_moved(format!(
                "PipeWire could not be surveyed ({error})"
            ))],
        ),
        None => (
            None,
            vec![not_moved("PipeWire could not be surveyed".into())],
        ),
    }
}

/// How long the survey waits for PipeWire's answers.
#[cfg(all(target_os = "linux", feature = "pipewire"))]
const SURVEY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What PipeWire's survey (§5.2) says of moving its graph: this
/// process's nodes left out, by its pid. Settings that cannot be read
/// fail closed ([`crate::survey::Survey::readable`]). Linux with the
/// `pipewire` feature; elsewhere there is nothing to survey.
pub fn judge(force_shared: bool) -> Result<Result<Vec<String>, MatchRefusal>, String> {
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    {
        let survey = crate::survey::read(SURVEY_WAIT)?;
        survey.readable()?;
        let own = crate::survey::Own {
            pid: std::process::id(),
        };
        Ok(crate::survey::evaluate(&survey, &own, force_shared))
    }
    #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
    {
        let _ = force_shared;
        Err("this build has no PipeWire".into())
    }
}

/// One status tick of a card under [`Watch`]: says what changed, makes
/// the card again (`remake`) when the probe says so (a remake that fails
/// ends the command with why: the card is gone then), says and counts
/// when the card stopped driving (`not_driving`: now, and news), and
/// gives the status
/// line's words for the card: [`Watch::short`] of `plain`, and the times
/// the card was made again while not 0.
pub fn tick(
    watch: &mut Watch,
    now: i64,
    graph_rate: u32,
    (not_driving, news): (bool, bool),
    plain: &'static str,
    mut remake: impl FnMut() -> Result<(), String>,
) -> Result<String, String> {
    for act in watch.see(now, graph_rate) {
        match act {
            Act::Say(line) => eprintln!("{line}"),
            Act::Remake => remake()?,
        }
    }
    if news {
        watch.not_driving += 1;
        eprintln!("{NOT_DRIVING_WORDS}");
    }
    Ok(status(watch, not_driving, plain))
}

/// The status line's words for the card (see [`tick`]).
fn status(watch: &Watch, not_driving: bool, plain: &'static str) -> String {
    match watch.remakes() {
        0 => watch.short(plain, not_driving).to_owned(),
        n => format!("{}, made again {n}", watch.short(plain, not_driving)),
    }
}

/// What to say at the end of a run: the times the card was made again
/// without the force, and that PipeWire may keep the rate (§5.4, §5.6).
pub fn closing(watch: &Watch) -> Vec<String> {
    let mut lines = Vec::new();
    match watch.remakes() {
        0 => {}
        1 => lines.push("The card was made again once, without the force.".to_owned()),
        n => lines.push(format!(
            "The card was made again {n} times, without the force."
        )),
    }
    match watch.not_driving {
        0 => {}
        1 => lines.push("The card did not drive PipeWire's graph once.".to_owned()),
        n => lines.push(format!(
            "The card did not drive PipeWire's graph {n} times."
        )),
    }
    lines.extend(watch.at_end().map(str::to_owned));
    lines
}

/// Why `receive` or `send` refuses `--rate-mismatch` or
/// `--force-shared-rate` as given (§6.1), if it does: `card` whether
/// `--card` was given, `sound_card` whether `--play`, `--device`,
/// `--input` or `--input-device` was.
pub fn flags_refused(
    mismatch: Option<RateMismatch>,
    force_shared: bool,
    card: bool,
    sound_card: bool,
) -> Option<String> {
    if mismatch.is_none() && !force_shared {
        return None;
    }
    if !card {
        return Some(if sound_card {
            "this command resamples (its card runs on its own clock); --rate-mismatch is for \
             the card commands."
                .into()
        } else {
            "--rate-mismatch and --force-shared-rate are for --card.".into()
        });
    }
    (force_shared && mismatch != Some(RateMismatch::Match))
        .then(|| "--force-shared-rate is for --rate-mismatch match.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    /// T11 (a): the graph takes the force within 2 s: matched.
    #[test]
    fn t11a_a_force_taken_within_the_probe_is_matched() {
        let mut probe = MatchProbe::new(44_100, 0);
        assert_eq!(probe.see(0, 0), None);
        assert_eq!(probe.see(S / 2, 48_000), None);
        assert_eq!(probe.see(S, 48_000), None);
        assert_eq!(probe.see(2 * S, 44_100), Some(ProbeEvent::Matched));
        assert!(probe.matched());
        assert_eq!(probe.see(3 * S, 44_100), None);
    }

    /// T11 (b): not taken: `NotTaken`, one remake without the force,
    /// counted.
    #[test]
    fn t11b_a_force_not_taken_is_said_and_the_card_made_again_once() {
        let mut watch = Watch::new(44_100, true, 0);
        assert!(watch.see(0, 48_000).is_empty());
        assert!(watch.see(S, 48_000).is_empty());
        let acts = watch.see(2 * S, 48_000);
        assert_eq!(
            acts,
            [
                Act::Say(
                    "PipeWire did not move to 44100 Hz within 2 s; the card was made again \
                     without the force (a short gap)."
                        .into()
                ),
                Act::Remake
            ]
        );
        assert_eq!(watch.remakes(), 1);
        assert!(!watch.forced());
        assert_eq!(watch.at_end(), None);
        let mut probe = MatchProbe::new(44_100, 0);
        probe.see(0, 48_000);
        assert_eq!(
            probe.see(2 * S, 48_000),
            Some(ProbeEvent::NotTaken { graph: 48_000 })
        );
    }

    /// T11 (c): not taken, then the graph moves at 5 s after the remake:
    /// no "matched", and no second remake.
    #[test]
    fn t11c_a_graph_that_moves_after_the_remake_is_not_a_match() {
        let mut watch = Watch::new(44_100, true, 0);
        watch.see(0, 48_000);
        assert!(watch.see(2 * S, 48_000).contains(&Act::Remake));
        assert!(watch.see(5 * S, 44_100).is_empty());
        assert!(watch.see(6 * S, 48_000).is_empty());
        assert!(watch.see(9 * S, 48_000).is_empty());
        assert_eq!(watch.remakes(), 1);
        assert_eq!(watch.short("native rate", false), "native rate");
    }

    /// T11 (d): lost, then regained.
    #[test]
    fn t11d_a_match_lost_and_regained_is_said_each_time() {
        let mut watch = Watch::new(44_100, true, 0);
        assert_eq!(
            watch.see(0, 44_100),
            [Act::Say(
                "PipeWire's graph moved to 44100 Hz to match the stream: nothing is resampled."
                    .into()
            )]
        );
        assert_eq!(watch.short("native rate", false), "matched");
        assert_eq!(
            watch.see(S, 48_000),
            [Act::Say(
                "match lost: PipeWire's graph moved to 48000 Hz (another program forced it); \
                 PipeWire converts."
                    .into()
            )]
        );
        assert_eq!(watch.short("resampled by PipeWire", false), "match lost");
        assert!(watch.see(2 * S, 48_000).is_empty());
        assert_eq!(
            watch.see(3 * S, 44_100),
            [Act::Say(
                "match regained: PipeWire's graph is back at 44100 Hz.".into()
            )]
        );
        assert_eq!(watch.at_end(), Some(RESTORE_WORDS));
        assert_eq!(watch.short("native rate", false), "matched");
        assert_eq!(watch.remakes(), 0);
        // Not driving is said on the status line, whatever else.
        assert_eq!(watch.short("native rate", true), "not driving");
    }

    /// I3 (PM ruling): a forced node that has not streamed within 5 s of
    /// its creation is made again without the force, said as not taken,
    /// and is then never "matched": a force left on it must not move the
    /// graph later, without a survey.
    #[test]
    fn t11e_a_forced_node_that_never_streams_is_made_again_without_the_force() {
        let mut watch = Watch::new(44_100, true, S);
        assert!(watch.see(S, 0).is_empty());
        assert!(watch.see(5 * S, 0).is_empty());
        assert!(watch.see(6 * S - 1, 0).is_empty());
        assert_eq!(
            watch.see(6 * S, 0),
            [
                Act::Say(
                    "PipeWire did not start the card within 5 s, so the force was not taken; \
                     the card was made again without the force (a short gap)."
                        .into()
                ),
                Act::Remake
            ]
        );
        assert_eq!(watch.remakes(), 1);
        assert!(!watch.forced());
        assert!(watch.see(7 * S, 44_100).is_empty());
        assert_eq!(watch.short("native rate", false), "native rate");
        assert_eq!(watch.at_end(), None);
        // A node that streams in time is probed as before.
        let mut late = Watch::new(44_100, true, 0);
        assert!(late.see(4 * S, 0).is_empty());
        assert!(late.see(4 * S + 1, 48_000).is_empty());
        assert!(late.see(5 * S, 48_000).is_empty());
        assert!(late
            .see(6 * S, 44_100)
            .iter()
            .any(|act| matches!(act, Act::Say(_))));
        assert_eq!(late.remakes(), 0);
    }

    #[test]
    fn under_keep_the_watch_says_nothing() {
        let mut watch = Watch::new(44_100, false, 0);
        assert!(watch.see(0, 48_000).is_empty());
        assert!(watch.see(9 * S, 44_100).is_empty());
        assert_eq!(watch.short("native rate", false), "native rate");
    }

    /// T12: at its edge, `NOT_DRIVING_RUN - 1` cycles not driving give no
    /// event, `NOT_DRIVING_RUN` give one; a cycle that drives in between
    /// restarts the run; cycles while not streaming count for nothing.
    #[test]
    fn t12_not_driving_is_said_after_a_run_of_cycles() {
        let mut counter = NotDriving::default();
        for _ in 0..NOT_DRIVING_RUN - 1 {
            assert!(!counter.cycle(true, false));
        }
        assert!(!counter.now());
        assert!(counter.cycle(true, false));
        assert!(counter.now());
        // Once.
        assert!(!counter.cycle(true, false));
        // Driving restarts the run.
        assert!(!counter.cycle(true, true));
        assert!(!counter.now());
        for _ in 0..NOT_DRIVING_RUN - 1 {
            assert!(!counter.cycle(true, false));
        }
        assert!(!counter.cycle(true, true));
        for _ in 0..NOT_DRIVING_RUN - 1 {
            assert!(!counter.cycle(true, false));
        }
        // Not streaming: no count, no restart.
        for _ in 0..10 {
            assert!(!counter.cycle(false, false));
        }
        assert!(counter.cycle(true, false));
    }

    #[test]
    fn the_status_line_and_the_closing_lines_count_the_remakes() {
        let mut watch = Watch::new(44_100, true, 0);
        watch.see(0, 48_000);
        assert_eq!(status(&watch, false, "native rate"), "native rate");
        assert!(closing(&watch).is_empty());
        watch.see(2 * S, 48_000);
        assert_eq!(
            status(&watch, false, "resampled by PipeWire"),
            "resampled by PipeWire, made again 1"
        );
        assert_eq!(
            closing(&watch),
            ["The card was made again once, without the force."]
        );
        let mut moved = Watch::new(44_100, true, 0);
        moved.see(0, 44_100);
        assert_eq!(closing(&moved), [RESTORE_WORDS]);
    }

    /// §5.5: not driving is said and counted, at the end.
    #[test]
    fn not_driving_is_counted_and_said_at_the_end() {
        let mut watch = Watch::new(44_100, false, 0);
        tick(&mut watch, 0, 48_000, (true, true), "plain", || Ok(())).unwrap();
        tick(&mut watch, S, 48_000, (true, false), "plain", || Ok(())).unwrap();
        assert_eq!(
            closing(&watch),
            ["The card did not drive PipeWire's graph once."]
        );
        tick(&mut watch, 2 * S, 48_000, (true, true), "plain", || Ok(())).unwrap();
        assert_eq!(
            closing(&watch),
            ["The card did not drive PipeWire's graph 2 times."]
        );
    }

    #[test]
    fn a_remake_that_fails_ends_the_tick_with_why() {
        let mut watch = Watch::new(44_100, true, 0);
        let mut asked = 0;
        tick(&mut watch, 0, 48_000, (false, false), "plain", || Ok(())).unwrap();
        let ended = tick(&mut watch, 2 * S, 48_000, (false, false), "plain", || {
            asked += 1;
            Err("the card's thread stopped".into())
        });
        assert_eq!(ended, Err("the card's thread stopped".into()));
        assert_eq!(asked, 1);
    }

    #[test]
    fn under_keep_nothing_is_forced_or_said() {
        assert_eq!(
            start_plan(RateMismatch::Keep, 44_100, None),
            (None, Vec::new())
        );
    }

    #[test]
    fn under_match_a_clear_survey_forces_the_rate() {
        assert_eq!(
            start_plan(RateMismatch::Match, 44_100, Some(Ok(Ok(Vec::new())))),
            (Some(44_100), Vec::new())
        );
        let (force, said) = start_plan(
            RateMismatch::Match,
            44_100,
            Some(Ok(Ok(vec!["Firefox".into(), "mpv".into()]))),
        );
        assert_eq!(force, Some(44_100));
        assert_eq!(
            said,
            [
                "--force-shared-rate: PipeWire's graph is moved to 44100 Hz although other \
              programs use it (Firefox, mpv)."
            ]
        );
    }

    #[test]
    fn under_match_a_refusal_keeps_the_graph_and_says_why() {
        let (force, said) = start_plan(
            RateMismatch::Match,
            44_100,
            Some(Ok(Err(MatchRefusal::shared_graph(vec!["Firefox".into()])))),
        );
        assert_eq!(force, None);
        assert_eq!(
            said,
            [
                "--rate-mismatch match: PipeWire's graph was not moved to 44100 Hz: other \
              programs are using PipeWire (Firefox); --force-shared-rate moves it anyway. \
              PipeWire converts, as under keep."
            ]
        );
        let (force, said) = start_plan(
            RateMismatch::Match,
            44_100,
            Some(Ok(Err(MatchRefusal::forced_by_user(48_000)))),
        );
        assert_eq!(force, None);
        assert!(
            said[0].contains("PipeWire's settings force 48000 Hz"),
            "{said:?}"
        );
        // A survey that failed fails closed.
        let (force, said) = start_plan(
            RateMismatch::Match,
            44_100,
            Some(Err("PipeWire did not answer within 2 s".into())),
        );
        assert_eq!(force, None);
        assert_eq!(
            said,
            [
                "--rate-mismatch match: PipeWire's graph was not moved to 44100 Hz: PipeWire \
              could not be surveyed (PipeWire did not answer within 2 s). PipeWire converts, \
              as under keep."
            ]
        );
    }

    /// §6.1: the cpal paths take neither option; nor does a command with
    /// no card; `--force-shared-rate` only with `match`.
    #[test]
    fn the_flags_are_refused_where_they_do_not_apply() {
        let resamples = "this command resamples (its card runs on its own clock); \
                         --rate-mismatch is for the card commands.";
        for (mismatch, force) in [
            (Some(RateMismatch::Match), false),
            (Some(RateMismatch::Keep), false),
            (None, true),
        ] {
            assert_eq!(
                flags_refused(mismatch, force, false, true).as_deref(),
                Some(resamples)
            );
            assert_eq!(
                flags_refused(mismatch, force, false, false).as_deref(),
                Some("--rate-mismatch and --force-shared-rate are for --card.")
            );
        }
        assert_eq!(flags_refused(None, false, false, true), None);
        assert_eq!(
            flags_refused(Some(RateMismatch::Match), true, true, false),
            None
        );
        assert_eq!(
            flags_refused(Some(RateMismatch::Keep), false, true, false),
            None
        );
        assert_eq!(
            flags_refused(Some(RateMismatch::Keep), true, true, false).as_deref(),
            Some("--force-shared-rate is for --rate-mismatch match.")
        );
        assert_eq!(
            flags_refused(None, true, true, false).as_deref(),
            Some("--force-shared-rate is for --rate-mismatch match.")
        );
    }
}
