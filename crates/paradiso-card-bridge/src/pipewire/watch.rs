// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Linux bridge host's watch of its graph, pure: the survey asked of
//! another thread and polled ([`SurveyAsk`]), and the probe of a forced
//! rate turned into the host's news and remakes ([`HostWatch`]). Built
//! and tested everywhere; the host itself needs PipeWire.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::task::Poll;
use std::time::Duration;

use super::probe::{MatchProbe, ProbeEvent};
use crate::host::{CardNews, OwnError};
use crate::rules::MatchRefusal;

/// What a survey of PipeWire judged ([`super::judge`]): yes, with what
/// `--force-shared-rate` overrode; no, with why; or the survey failed.
pub(crate) type Judged = Result<Result<Vec<String>, MatchRefusal>, String>;

/// How long a survey's answer is waited for, and kept, after it was asked:
/// the survey gives up after its own 2 s ([`super::SURVEY_WAIT`]). An
/// answer the bridge did not come back for within this is not used: the
/// next move is surveyed afresh.
pub(crate) const SURVEY_FRESH_NS: i64 = 5_000_000_000;

/// A survey asked of another thread for a move, polled on the bridge's
/// main thread ([`CardHost::may_move`](crate::CardHost::may_move)) so that
/// its passes never wait for it.
#[derive(Debug, Default)]
pub(crate) struct SurveyAsk {
    /// The rate surveyed for, when, and where its answer comes.
    asked: Option<(u32, i64, Receiver<Judged>)>,
}

impl SurveyAsk {
    /// Whether the card may move to `rate`, asked at local time `now`: the
    /// answer of the survey asked for that rate, once it has come (used
    /// once), yes with what `--force-shared-rate` overrode (empty when
    /// nothing); pending while it has not. A survey is started (`start`, which
    /// gives where its answer will come) when none is under way for that
    /// rate, or the one under way is older than [`SURVEY_FRESH_NS`]. A
    /// survey that failed, or whose thread ended with no answer, refuses
    /// ([`MatchRefusal::Failed`]): it fails closed.
    pub(crate) fn poll(
        &mut self,
        rate: u32,
        now: i64,
        start: impl FnOnce() -> Receiver<Judged>,
    ) -> Poll<Result<Vec<String>, MatchRefusal>> {
        let under_way = self
            .asked
            .as_ref()
            .is_some_and(|(asked, at, _)| *asked == rate && now - at <= SURVEY_FRESH_NS);
        if !under_way {
            self.asked = Some((rate, now, start()));
            return Poll::Pending;
        }
        let Some((_, _, answer)) = &self.asked else {
            return Poll::Pending;
        };
        let judged = match answer.try_recv() {
            Ok(judged) => judged,
            Err(TryRecvError::Empty) => return Poll::Pending,
            Err(TryRecvError::Disconnected) => Err("the survey ended with no answer".into()),
        };
        self.asked = None;
        Poll::Ready(match judged {
            Ok(Ok(overridden)) => Ok(overridden),
            Ok(Err(why)) => Err(why),
            Err(words) => Err(MatchRefusal::failed(format!(
                "PipeWire could not be surveyed: {words}"
            ))),
        })
    }
}

/// The probe of the card made with a forced rate and the match that
/// follows, as the host's news ([`CardHost::news`](crate::CardHost::news))
/// and remakes ([`CardHost::remake_due`](crate::CardHost::remake_due)).
#[derive(Debug, Default)]
pub(crate) struct HostWatch {
    probe: Option<MatchProbe>,
    /// News to tell, oldest first.
    news: VecDeque<CardNews>,
    /// The card is to be made again without the force: told once it is.
    remake: Option<CardNews>,
}

impl HostWatch {
    /// The card was made at local time `now` with its rate, `rate` Hz,
    /// forced: probed from now on (whatever was probed before goes).
    pub(crate) fn forced(&mut self, rate: u32, now: i64) {
        self.probe = Some(MatchProbe::new(rate, now));
        self.remake = None;
    }

    /// The card was made again unforced at its rate for something else (a
    /// move not forced): nothing to probe.
    pub(crate) fn unforced(&mut self) {
        self.probe = None;
        self.remake = None;
    }

    /// The graph's rate at local time `now`, as the card last read it (0:
    /// not known yet).
    pub(crate) fn see(&mut self, now: i64, graph: u32) {
        if self.remake.is_some() {
            return;
        }
        let Some(event) = self.probe.as_mut().and_then(|probe| probe.see(now, graph)) else {
            return;
        };
        match event {
            // Told by the bridge as it moved the card.
            ProbeEvent::Matched => {}
            ProbeEvent::NotStarted => self.remake = Some(CardNews::NotStarted),
            ProbeEvent::NotTaken { graph } => self.remake = Some(CardNews::NotTaken { graph }),
            ProbeEvent::Lost { graph } => self.news.push_back(CardNews::MatchLost { graph }),
            ProbeEvent::Regained => self.news.push_back(CardNews::MatchRegained),
        }
    }

    /// The rate the card is forced to, while it is (probed).
    pub(crate) fn forced_rate(&self) -> Option<u32> {
        self.probe.as_ref().map(MatchProbe::rate)
    }

    /// Whether the card is to be made again without the force.
    pub(crate) fn remake_due(&self) -> bool {
        self.remake.is_some()
    }

    /// The card was made again without the force: why is told, and nothing
    /// more is probed.
    pub(crate) fn remade(&mut self) {
        self.probe = None;
        self.news.extend(self.remake.take());
    }

    /// The remake failed: nothing is told of it (the host's trouble says
    /// why), and nothing more is probed or remade.
    pub(crate) fn remake_failed(&mut self) {
        self.probe = None;
        self.remake = None;
    }

    /// The card moved although `programs` were using PipeWire, as
    /// `--force-shared-rate` allows: told, when there were any.
    pub(crate) fn overridden(&mut self, programs: Vec<String>) {
        if !programs.is_empty() {
            self.news
                .push_back(CardNews::SharedGraphOverridden { programs });
        }
    }

    /// The card did not drive its graph for a run of cycles.
    pub(crate) fn not_driving(&mut self) {
        self.news.push_back(CardNews::NotDriving);
    }

    /// The next news to tell.
    pub(crate) fn news(&mut self) -> Option<CardNews> {
        self.news.pop_front()
    }
}

/// Runs `judge` (the survey) on a thread of its own: where its answer
/// will come. The caller never waits for it ([`SurveyAsk::poll`]). A
/// thread that cannot be started drops the answer's sender, so the
/// survey fails closed.
pub(crate) fn survey_on_a_thread(
    judge: impl FnOnce() -> Judged + Send + 'static,
) -> Receiver<Judged> {
    let (answer, answers) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("paradiso-pw-survey".into())
        .spawn(move || {
            let _ = answer.send(judge());
        });
    answers
}

/// Why the card's thread could not make the card at first.
#[derive(Debug)]
pub(crate) enum Unmade {
    /// PipeWire could not be reached.
    NoServer,
    /// It could not make the card, with why.
    Failed(String),
}

/// The card's thread's first answer, waited for up to `wait`: the card,
/// or why not. On every way of not getting it (a failure, no server, a
/// time-out, a thread gone) `stop` is called first, so that the thread
/// takes down anything it made, now or once it gets there, and nothing
/// of a card that `own` gave up on stays in PipeWire.
pub(crate) fn first_answer<T>(
    made: &Receiver<Result<T, Unmade>>,
    wait: Duration,
    stop: impl FnOnce(),
) -> Result<T, OwnError> {
    let error = match made.recv_timeout(wait) {
        Ok(Ok(made)) => return Ok(made),
        Ok(Err(Unmade::NoServer)) => OwnError::Missing,
        Ok(Err(Unmade::Failed(words))) => OwnError::Other(words),
        Err(RecvTimeoutError::Timeout) => OwnError::Other(format!(
            "PipeWire did not make the card within {} s",
            wait.as_secs()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            OwnError::Other("the card's thread ended before it made the card".into())
        }
    };
    stop();
    Err(error)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::pipewire::{MATCH_PROBE_NS, START_DEADLINE_NS};

    const S: i64 = 1_000_000_000;

    /// The survey is started once for a rate, pending until it answers,
    /// and its answer used once: the next move is surveyed afresh.
    #[test]
    fn a_survey_is_pending_until_it_answers_and_its_answer_is_used_once() {
        let mut ask = SurveyAsk::default();
        let (answer, answers) = mpsc::channel();
        let answers = std::cell::Cell::new(Some(answers));
        let started = std::cell::Cell::new(0);
        let start = || {
            started.set(started.get() + 1);
            answers.take().unwrap_or_else(|| mpsc::channel().1)
        };
        assert_eq!(ask.poll(96_000, 0, start), Poll::Pending);
        assert_eq!(ask.poll(96_000, S / 20, start), Poll::Pending);
        answer.send(Ok(Ok(Vec::new()))).unwrap();
        assert_eq!(ask.poll(96_000, S / 10, start), Poll::Ready(Ok(Vec::new())));
        assert_eq!(started.get(), 1);
        // Asked again: surveyed again.
        assert_eq!(ask.poll(96_000, S, start), Poll::Pending);
        assert_eq!(started.get(), 2);
    }

    #[test]
    fn a_survey_refuses_with_why_and_fails_closed() {
        let refuse = |judged: Judged| {
            let mut ask = SurveyAsk::default();
            let (answer, answers) = mpsc::channel();
            assert_eq!(ask.poll(44_100, 0, || answers), Poll::Pending);
            answer.send(judged).unwrap();
            ask.poll(44_100, 1, || unreachable!())
        };
        assert_eq!(
            refuse(Ok(Err(MatchRefusal::shared_graph(vec!["mpv".into()])))),
            Poll::Ready(Err(MatchRefusal::shared_graph(vec!["mpv".into()])))
        );
        assert_eq!(
            refuse(Err("PipeWire did not answer within 2 s".into())),
            Poll::Ready(Err(MatchRefusal::failed(
                "PipeWire could not be surveyed: PipeWire did not answer within 2 s"
            )))
        );
        // Overridden by the flag: yes, with what it overrode.
        assert_eq!(
            refuse(Ok(Ok(vec!["mpv".into()]))),
            Poll::Ready(Ok(vec!["mpv".to_string()]))
        );
        // A survey whose thread ended with no answer.
        let mut ask = SurveyAsk::default();
        assert_eq!(ask.poll(44_100, 0, || mpsc::channel().1), Poll::Pending);
        assert_eq!(
            ask.poll(44_100, 1, || unreachable!()),
            Poll::Ready(Err(MatchRefusal::failed(
                "PipeWire could not be surveyed: the survey ended with no answer"
            )))
        );
    }

    /// A survey for another rate, or older than it may be, is not used: a
    /// new one is started.
    #[test]
    fn a_survey_for_another_rate_or_too_old_is_asked_again() {
        let mut ask = SurveyAsk::default();
        let mut senders = Vec::new();
        let mut started = 0;
        let mut start = || {
            started += 1;
            let (answer, answers) = mpsc::channel();
            answer.send(Ok(Ok(Vec::new()))).unwrap();
            senders.push(answer);
            answers
        };
        assert_eq!(ask.poll(96_000, 0, &mut start), Poll::Pending);
        // Another rate: the answer for 96 kHz is not used.
        assert_eq!(ask.poll(44_100, 1, &mut start), Poll::Pending);
        // Within its time: used.
        assert_eq!(
            ask.poll(44_100, 1 + SURVEY_FRESH_NS, &mut start),
            Poll::Ready(Ok(Vec::new()))
        );
        // Too old: asked again.
        assert_eq!(ask.poll(48_000, 10, &mut start), Poll::Pending);
        assert_eq!(
            ask.poll(48_000, 11 + SURVEY_FRESH_NS, &mut start),
            Poll::Pending
        );
        drop(start);
        assert_eq!(started, 4);
    }

    /// The force a bench's remake keeps (`PwCardHooks::ask_remake`): the
    /// card's rate while it is forced and probed, matched or lost; none
    /// once it was made again without it, or never forced.
    #[test]
    fn the_force_kept_is_the_cards_while_probed() {
        let mut watch = HostWatch::default();
        assert_eq!(watch.forced_rate(), None);
        watch.forced(44_100, 0);
        assert_eq!(watch.forced_rate(), Some(44_100));
        watch.see(1, 44_100);
        watch.see(2, 48_000);
        assert_eq!(watch.news(), Some(CardNews::MatchLost { graph: 48_000 }));
        assert_eq!(watch.forced_rate(), Some(44_100));
        watch.unforced();
        assert_eq!(watch.forced_rate(), None);
        watch.forced(44_100, 0);
        watch.see(MATCH_PROBE_NS, 48_000);
        watch.see(MATCH_PROBE_NS + MATCH_PROBE_NS, 48_000);
        assert!(watch.remake_due());
        watch.remade();
        assert_eq!(watch.forced_rate(), None);
    }

    /// T13, the host's probe: a force not taken within 2 s asks for one
    /// remake, and is told (`NotTaken`) once the card was made again; a
    /// card that never starts likewise after 5 s (`NotStarted`); nothing is
    /// probed after.
    #[test]
    fn a_force_not_taken_asks_for_a_remake_and_is_told_after_it() {
        let mut watch = HostWatch::default();
        watch.forced(44_100, 0);
        watch.see(0, 48_000);
        assert!(!watch.remake_due());
        watch.see(MATCH_PROBE_NS - 1, 48_000);
        assert!(!watch.remake_due());
        watch.see(MATCH_PROBE_NS, 48_000);
        assert!(watch.remake_due());
        assert_eq!(watch.news(), None);
        watch.remade();
        assert!(!watch.remake_due());
        assert_eq!(watch.news(), Some(CardNews::NotTaken { graph: 48_000 }));
        // Nothing more: the graph moving later is no match, and no loss.
        watch.see(9 * S, 44_100);
        watch.see(10 * S, 48_000);
        assert_eq!(watch.news(), None);
        assert!(!watch.remake_due());

        let mut watch = HostWatch::default();
        watch.forced(44_100, S);
        watch.see(S + START_DEADLINE_NS - 1, 0);
        assert!(!watch.remake_due());
        watch.see(S + START_DEADLINE_NS, 0);
        assert!(watch.remake_due());
        watch.remade();
        assert_eq!(watch.news(), Some(CardNews::NotStarted));
    }

    #[test]
    fn a_match_lost_and_regained_is_news_and_no_remake() {
        let mut watch = HostWatch::default();
        watch.forced(44_100, 0);
        watch.see(S, 44_100);
        assert_eq!(watch.news(), None);
        watch.see(2 * S, 48_000);
        watch.see(3 * S, 44_100);
        watch.not_driving();
        assert_eq!(watch.news(), Some(CardNews::MatchLost { graph: 48_000 }));
        assert_eq!(watch.news(), Some(CardNews::MatchRegained));
        assert_eq!(watch.news(), Some(CardNews::NotDriving));
        assert!(!watch.remake_due());
    }

    #[test]
    fn a_remake_that_failed_is_not_told_and_not_asked_again() {
        let mut watch = HostWatch::default();
        watch.forced(44_100, 0);
        watch.see(0, 48_000);
        watch.see(MATCH_PROBE_NS, 48_000);
        assert!(watch.remake_due());
        watch.remake_failed();
        assert!(!watch.remake_due());
        watch.see(9 * S, 48_000);
        assert!(!watch.remake_due());
        assert_eq!(watch.news(), None);
        // Unforced: nothing probed.
        let mut watch = HostWatch::default();
        watch.forced(44_100, 0);
        watch.unforced();
        watch.see(9 * S, 0);
        assert!(!watch.remake_due());
    }

    /// The survey's thread answers later; asking never waits for it.
    #[test]
    fn a_slow_survey_on_its_thread_does_not_hold_the_asker() {
        let mut ask = SurveyAsk::default();
        let asked = std::time::Instant::now();
        let slow = || {
            std::thread::sleep(Duration::from_millis(300));
            Ok(Ok(vec!["mpv".to_string()]))
        };
        assert_eq!(
            ask.poll(44_100, 0, || survey_on_a_thread(slow)),
            Poll::Pending
        );
        assert_eq!(ask.poll(44_100, 1, || unreachable!()), Poll::Pending);
        assert!(asked.elapsed() < Duration::from_millis(150));
        let answer = loop {
            if let Poll::Ready(answer) = ask.poll(44_100, 2, || unreachable!()) {
                break answer;
            }
            assert!(asked.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(answer, Ok(vec!["mpv".to_string()]));
    }

    /// `own` stops the card's thread on every way of failing, and not when
    /// the card was made.
    #[test]
    fn the_cards_thread_is_stopped_whenever_the_card_is_not_had() {
        let stops = std::cell::Cell::new(0);
        let stop = || stops.set(stops.get() + 1);
        let wait = Duration::from_millis(20);

        let (made, answer) = mpsc::channel::<Result<u8, Unmade>>();
        made.send(Ok(7)).unwrap();
        assert_eq!(first_answer(&answer, wait, stop), Ok(7));
        assert_eq!(stops.get(), 0);

        made.send(Err(Unmade::Failed("no".into()))).unwrap();
        assert_eq!(
            first_answer(&answer, wait, stop),
            Err(OwnError::Other("no".into()))
        );
        assert_eq!(stops.get(), 1);

        made.send(Err(Unmade::NoServer)).unwrap();
        assert_eq!(first_answer(&answer, wait, stop), Err(OwnError::Missing));
        assert_eq!(stops.get(), 2);

        // A time-out: nothing came.
        assert!(matches!(
            first_answer(&answer, wait, stop),
            Err(OwnError::Other(_))
        ));
        assert_eq!(stops.get(), 3);

        // The thread gone.
        drop(made);
        assert!(matches!(
            first_answer(&answer, wait, stop),
            Err(OwnError::Other(_))
        ));
        assert_eq!(stops.get(), 4);
    }

    #[test]
    fn programs_overridden_are_news_and_none_is_not() {
        let mut watch = HostWatch::default();
        watch.overridden(Vec::new());
        assert_eq!(watch.news(), None);
        watch.overridden(vec!["mpv".into()]);
        assert_eq!(
            watch.news(),
            Some(CardNews::SharedGraphOverridden {
                programs: vec!["mpv".into()]
            })
        );
    }
}
