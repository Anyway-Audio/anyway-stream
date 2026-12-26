// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The rules of the keep-alive, with no I/O: what each sign says of the
//! receiver, when a stream stops for want of one and when it goes on.

use super::{KeepAlive, KeepAliveState, StopReason};

const S: i64 = 1_000_000_000;

/// A receiver that was heard and is not any more is taken to be gone after
/// this. AES67-2023 6.3 says 60 s; the rest is left for the look that
/// finds it. It holds seven answers, so that a line that loses three
/// packets in ten does not end a stream.
pub(super) const SILENCE_NS: i64 = 45 * S;
/// Under strict, a receiver never heard is waited for this long.
pub(super) const NEVER_HEARD_NS: i64 = 55 * S;
/// Nothing heard for this long from the start: it is said.
pub(super) const UNHEARD_NS: i64 = 15 * S;
/// Its machine refuses the port for this long, no refusal further than
/// [`REFUSAL_GAP_NS`] from the one before: nothing receives there.
pub(super) const REFUSED_NS: i64 = 30 * S;
const REFUSAL_GAP_NS: i64 = 10 * S;
/// After a goodbye, a receiver started again has this long to report.
pub(super) const GOODBYE_NS: i64 = 5 * S;
/// Nobody on the own network has the address (ARP) for this long. Nothing
/// reaches it meanwhile, so stopping costs a receiver nothing; and the
/// system itself takes up to 53 s to notice.
pub(super) const ABSENT_NS: i64 = 7 * S;
/// While stopped, the receiver is looked for this often.
pub(super) const LOOK_NS: i64 = 2 * S;
/// A port that was refused and is not any more, three looks long, is open.
pub(super) const OPEN_NS: i64 = 3 * LOOK_NS + S;
/// A machine that is there while its receiver stays silent is given the
/// stream again after this: a firewall may have come between.
pub(super) const PRESENT_AGAIN_NS: i64 = 300 * S;
/// How old a sign that the machine is there may be to count as "now".
const FRESH_NS: i64 = 12 * S;

/// The sender's own reports that an answer may name.
const REPORTS_KEPT: usize = 16;

/// What the keep-alive knows of one receiver. Every time is given from
/// outside, in nanoseconds, and none may be before the last.
#[derive(Debug)]
pub(super) struct Judge {
    policy: KeepAlive,
    /// The reports sent, newest last: the middle of each one's NTP time,
    /// and when it was sent.
    sent: [(u32, i64); REPORTS_KEPT],
    next_sent: usize,
    /// Sending since.
    since: i64,
    /// When the newest report of ours that the receiver answered was sent,
    /// and the newest ping its machine answered: it was alive after that.
    /// The time of the question, never of the answer, so that an answer
    /// caught and played again proves nothing new.
    reported: Option<i64>,
    pinged: Option<i64>,
    /// When its machine last answered ARP, by the system's own table.
    present: Option<i64>,
    absent_since: Option<i64>,
    /// The first and the last refusal of its port, in one run.
    refused: Option<(i64, i64)>,
    goodbye: Option<i64>,
    stopped: Option<(StopReason, i64)>,
    stops: u64,
}

impl Judge {
    pub(super) fn new(policy: KeepAlive, now: i64) -> Judge {
        Judge {
            policy,
            sent: [(0, i64::MIN); REPORTS_KEPT],
            next_sent: 0,
            since: now,
            reported: None,
            pinged: None,
            present: None,
            absent_since: None,
            refused: None,
            goodbye: None,
            stopped: None,
            stops: 0,
        }
    }

    /// A sender report left at `now`; `middle` is what an answer repeats.
    pub(super) fn report_sent(&mut self, middle: u32, now: i64) {
        self.sent[self.next_sent] = (middle, now);
        self.next_sent = (self.next_sent + 1) % REPORTS_KEPT;
    }

    /// A report on the stream came, naming `last_sr`, with a goodbye or
    /// not. Whether it proves anything: whoever wrote it saw a report of
    /// ours. One that does not is not a sign, neither of life nor of the
    /// end: anybody can write it.
    pub(super) fn report(&mut self, last_sr: u32, goodbye: bool, now: i64) -> bool {
        let asked = self
            .sent
            .iter()
            .filter(|(middle, at)| *middle == last_sr && *at != i64::MIN)
            .map(|(_, at)| *at)
            .max();
        let Some(asked) = asked.filter(|_| last_sr != 0) else {
            return false;
        };
        if goodbye {
            // An old goodbye played again names an older report.
            if self.reported.is_none_or(|r| asked >= r) && self.stopped.is_none() {
                self.goodbye.get_or_insert(now);
            }
            return true;
        }
        self.reported = self.reported.max(Some(asked));
        // The program is there after all.
        if self.refused.is_some_and(|(first, _)| asked > first) {
            self.refused = None;
        }
        true
    }

    /// Its machine answered the ping sent at `asked`.
    pub(super) fn answered(&mut self, asked: i64) {
        self.pinged = self.pinged.max(Some(asked));
    }

    /// Its machine said at `now` that nothing listens on the port.
    pub(super) fn refused(&mut self, now: i64) {
        self.refused = match self.refused {
            Some((first, last)) if now - last <= REFUSAL_GAP_NS => Some((first, now)),
            _ => Some((now, now)),
        };
    }

    /// Whether anybody on the own network has the address, as the system
    /// says at `now`; `None`: it does not say, or the address is elsewhere.
    pub(super) fn neighbour(&mut self, there: Option<bool>, now: i64) {
        match there {
            Some(true) => {
                self.present = Some(now);
                self.absent_since = None;
            }
            Some(false) => {
                self.absent_since.get_or_insert(now);
            }
            None => self.absent_since = None,
        }
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// Whether the receiver said goodbye, and may be started again.
    pub(super) fn doubtful(&self) -> bool {
        self.goodbye.is_some()
    }

    pub(super) fn stops(&self) -> u64 {
        self.stops
    }

    /// The newest sign of life: a report or a ping answered.
    pub(super) fn last_sign(&self) -> Option<i64> {
        self.reported.max(self.pinged)
    }

    fn strict(&self) -> bool {
        self.policy == KeepAlive::Strict
    }

    /// Why the stream is to stop at `now`, if it is.
    fn end(&mut self, now: i64) -> Option<StopReason> {
        if let Some(at) = self.goodbye {
            if self.reported.is_some_and(|r| r > at) {
                self.goodbye = None;
            } else if now - at >= GOODBYE_NS {
                return Some(StopReason::Goodbye);
            }
        }
        if let Some((first, last)) = self.refused {
            if last - first >= REFUSED_NS && now - last <= REFUSAL_GAP_NS {
                return Some(StopReason::Refused);
            }
        }
        if self.absent_since.is_some_and(|at| now - at >= ABSENT_NS) {
            return Some(StopReason::Absent);
        }
        match (self.reported, self.pinged) {
            (Some(at), _) if now - at >= SILENCE_NS => Some(StopReason::Silent),
            (None, Some(at)) if now - at >= SILENCE_NS => {
                if self.strict() || !self.here(now) {
                    return Some(StopReason::Silent);
                }
                // The machine is there and only its pings are gone: as
                // one never heard.
                self.pinged = None;
                None
            }
            (None, None) if self.strict() && now - self.since >= NEVER_HEARD_NS => {
                Some(StopReason::NeverHeard)
            }
            _ => None,
        }
    }

    /// Whether its machine is known to be there now.
    fn here(&self, now: i64) -> bool {
        let fresh = |at: Option<i64>| at.is_some_and(|at| now - at <= FRESH_NS);
        self.absent_since.is_none() && (fresh(self.present) || fresh(self.pinged))
    }

    /// Whether the stream stopped at `at` for `why` goes on at `now`; it
    /// then waits for reports again only if `Some(true)`.
    fn again(&self, why: StopReason, at: i64, now: i64) -> Option<bool> {
        if self.reported.is_some_and(|r| r > at) {
            return Some(true);
        }
        let pinged = self.pinged.is_some_and(|p| p > at);
        let refused_since = self
            .refused
            .filter(|(_, last)| *last >= at || why == StopReason::Refused);
        // It was refused while stopped, or stopped for that, and is not
        // any more: something listens there now.
        if let Some((_, last)) = refused_since {
            let open = now - last >= OPEN_NS && self.absent_since.is_none();
            let known = !self.strict() || self.pinged.is_some_and(|p| p > last);
            return (open && known).then_some(false);
        }
        if self.reported.is_none() && matches!(why, StopReason::Refused | StopReason::Goodbye) {
            return None;
        }
        if self.reported.is_none() {
            let back =
                pinged || !self.strict() && why == StopReason::Absent && self.present > Some(at);
            return back.then_some(false);
        }
        let kept_from = matches!(why, StopReason::Silent | StopReason::Absent)
            && !self.strict()
            && self.here(now)
            && now - at >= PRESENT_AGAIN_NS;
        kept_from.then_some(false)
    }

    /// Judges by what is known at `now`: the state, and with it whether
    /// the stream is sent.
    pub(super) fn judge(&mut self, now: i64) -> KeepAliveState {
        if self.policy == KeepAlive::Watch {
            self.goodbye = None;
            return self.sending(now);
        }
        match self.stopped {
            None => {
                if let Some(why) = self.end(now) {
                    self.stopped = Some((why, now));
                    self.stops += 1;
                }
            }
            Some((why, at)) => {
                if let Some(reports) = self.again(why, at, now) {
                    self.stopped = None;
                    self.since = now;
                    self.refused = None;
                    self.absent_since = None;
                    if !reports {
                        self.reported = None;
                        self.pinged = self.pinged.filter(|p| *p > at);
                    }
                }
                self.goodbye = None;
            }
        }
        match self.stopped {
            Some((why, _)) => KeepAliveState::Stopped(why),
            None => self.sending(now),
        }
    }

    fn sending(&self, now: i64) -> KeepAliveState {
        let fresh = |at: Option<i64>| at.is_some_and(|at| now - at < SILENCE_NS);
        if fresh(self.reported) {
            KeepAliveState::Reporting
        } else if fresh(self.pinged) {
            KeepAliveState::MachineOnly
        } else if now - self.since < UNHEARD_NS {
            KeepAliveState::Listening
        } else {
            KeepAliveState::Unheard
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A receiver as the network shows it, second by second.
    #[derive(Clone, Copy, Default)]
    struct Shown {
        reports: bool,
        pings: bool,
        refuses: bool,
        there: Option<bool>,
    }

    const ANYWAY: Shown = Shown {
        reports: true,
        pings: true,
        refuses: false,
        there: Some(true),
    };
    /// Nothing comes back, and the address is behind a router.
    const DARK: Shown = Shown {
        reports: false,
        pings: false,
        refuses: false,
        there: None,
    };

    struct Run {
        judge: Judge,
        now: i64,
        state: KeepAliveState,
        middle: u32,
    }

    impl Run {
        fn new(policy: KeepAlive) -> Run {
            Run {
                judge: Judge::new(policy, 0),
                now: 0,
                state: KeepAliveState::Listening,
                middle: 1,
            }
        }

        /// One second in which the receiver is as `shown`.
        fn second(&mut self, shown: Shown) {
            self.now += S;
            let every = if self.judge.stopped() { 2 } else { 5 };
            if self.now / S % every == 0 {
                self.middle += 1;
                self.judge.report_sent(self.middle, self.now);
                if shown.reports {
                    assert!(self.judge.report(self.middle, false, self.now));
                }
                if shown.pings {
                    self.judge.answered(self.now);
                }
                if shown.refuses {
                    self.judge.refused(self.now);
                }
            }
            self.judge.neighbour(shown.there, self.now);
            self.state = self.judge.judge(self.now);
        }

        fn seconds(&mut self, n: i64, shown: Shown) -> KeepAliveState {
            for _ in 0..n {
                self.second(shown);
            }
            self.state
        }

        /// Seconds until it stops, at most `most`.
        fn until_stopped(&mut self, most: i64, shown: Shown) -> Option<(i64, StopReason)> {
            for n in 1..=most {
                self.second(shown);
                if let KeepAliveState::Stopped(why) = self.state {
                    return Some((n, why));
                }
            }
            None
        }

        fn until_sending(&mut self, most: i64, shown: Shown) -> Option<i64> {
            (1..=most).find(|_| {
                self.second(shown);
                !self.judge.stopped()
            })
        }
    }

    const HOUR: i64 = 3600;

    #[test]
    fn a_receiver_that_reports_is_never_stopped() {
        for policy in [KeepAlive::Stop, KeepAlive::Strict] {
            let mut run = Run::new(policy);
            for _ in 0..3 * HOUR {
                run.second(ANYWAY);
                assert!(!run.judge.stopped());
            }
            assert_eq!(run.state, KeepAliveState::Reporting);
        }
    }

    #[test]
    fn one_that_was_heard_and_falls_silent_is_stopped_within_60_s() {
        for policy in [KeepAlive::Stop, KeepAlive::Strict] {
            for (before, after) in [
                (ANYWAY, DARK),
                // The program is dead, its machine is not.
                (
                    ANYWAY,
                    Shown {
                        reports: false,
                        ..ANYWAY
                    },
                ),
                (
                    Shown {
                        reports: false,
                        there: None,
                        ..ANYWAY
                    },
                    DARK,
                ),
            ] {
                let mut run = Run::new(policy);
                run.seconds(100, before);
                let (after_s, why) = run.until_stopped(60, after).expect("stopped");
                assert!(after_s >= 40, "{after_s}");
                assert_eq!(why, StopReason::Silent);
                // And goes on by itself when it is back.
                run.seconds(HOUR, DARK);
                assert!(run.judge.stopped());
                let back = run.until_sending(10, before).expect("back");
                assert!(back <= 2, "{back}");
            }
        }
    }

    #[test]
    fn one_never_heard_goes_on_with_a_warning_and_stops_under_strict() {
        let mut run = Run::new(KeepAlive::Stop);
        assert_eq!(run.seconds(14, DARK), KeepAliveState::Listening);
        assert_eq!(run.seconds(1, DARK), KeepAliveState::Unheard);
        assert_eq!(run.seconds(24 * HOUR, DARK), KeepAliveState::Unheard);
        assert_eq!(run.judge.stops(), 0);

        let mut run = Run::new(KeepAlive::Strict);
        let (after, why) = run.until_stopped(60, DARK).expect("stopped");
        assert_eq!((after, why), (55, StopReason::NeverHeard));
        assert!(run.until_sending(2, ANYWAY).is_some());
    }

    /// Whatever shows it: resolving an address (ARP) is not hearing from
    /// the receiver, for strict.
    #[test]
    fn a_machine_that_only_answers_arp_is_unheard() {
        let there = Shown {
            there: Some(true),
            ..DARK
        };
        assert_eq!(
            Run::new(KeepAlive::Stop).seconds(HOUR, there),
            KeepAliveState::Unheard
        );
        assert_eq!(
            Run::new(KeepAlive::Strict).seconds(HOUR, there),
            KeepAliveState::Stopped(StopReason::NeverHeard)
        );
    }

    #[test]
    fn an_address_nobody_has_stops_and_comes_back() {
        let nobody = Shown {
            there: Some(false),
            ..DARK
        };
        let mut run = Run::new(KeepAlive::Stop);
        let (after, why) = run.until_stopped(20, nobody).unwrap();
        assert_eq!((after, why), (8, StopReason::Absent));
        run.seconds(HOUR, nobody);
        assert!(run.judge.stopped());
        // A receiver that answers nothing but ARP is right too.
        let back = run.until_sending(
            5,
            Shown {
                there: Some(true),
                ..DARK
            },
        );
        assert_eq!(back, Some(1));
        assert_eq!(run.judge.stops(), 1);
    }

    #[test]
    fn a_refused_port_stops_after_30_s_and_an_open_one_goes_on() {
        let refused = Shown {
            refuses: true,
            reports: false,
            ..ANYWAY
        };
        for policy in [KeepAlive::Stop, KeepAlive::Strict] {
            let mut run = Run::new(policy);
            let (after, why) = run.until_stopped(60, refused).unwrap();
            assert_eq!((after, why), (35, StopReason::Refused));
            run.seconds(HOUR, refused);
            assert!(run.judge.stopped());
            // Another maker's receiver starts there: only the refusals end.
            let open = Shown {
                refuses: false,
                ..refused
            };
            let back = run.until_sending(20, open).expect("open");
            assert!(back <= 9, "{back}");
            assert_eq!(run.seconds(HOUR, open), KeepAliveState::MachineOnly);
        }
    }

    #[test]
    fn stray_refusals_and_refusals_beside_reports_stop_nothing() {
        let mut run = Run::new(KeepAlive::Stop);
        for n in 0..HOUR {
            run.second(ANYWAY);
            // Forged, all the time.
            run.judge.refused(run.now);
            assert!(!run.judge.stopped(), "{n}");
        }
        let mut run = Run::new(KeepAlive::Stop);
        for n in 0..HOUR {
            run.second(Shown {
                reports: false,
                ..ANYWAY
            });
            if n % 11 == 0 {
                run.judge.refused(run.now);
            }
            assert!(!run.judge.stopped(), "{n}");
        }
    }

    #[test]
    fn a_goodbye_stops_soon_and_a_restart_does_not() {
        let mut run = Run::new(KeepAlive::Stop);
        run.seconds(100, ANYWAY);
        assert!(run.judge.report(run.middle, true, run.now));
        let gone = Shown {
            reports: false,
            ..ANYWAY
        };
        let (after, why) = run.until_stopped(10, gone).unwrap();
        assert_eq!((after, why), (5, StopReason::Goodbye));
        // It said so itself: no trial later, only its report.
        run.seconds(HOUR, gone);
        assert!(run.judge.stopped());
        assert!(run.until_sending(2, ANYWAY).is_some());

        // Started again at once: its new report names a newer one of ours.
        run.seconds(100, ANYWAY);
        assert!(run.judge.report(run.middle, true, run.now));
        run.judge.report_sent(77, run.now + 1);
        assert!(run.judge.report(77, false, run.now + 2));
        assert_eq!(run.until_stopped(100, ANYWAY), None);
    }

    #[test]
    fn a_report_that_names_no_report_of_ours_is_no_sign() {
        let mut run = Run::new(KeepAlive::Stop);
        run.seconds(20, ANYWAY);
        for (last_sr, goodbye) in [(0, false), (0, true), (99_999, false), (99_999, true)] {
            assert!(!run.judge.report(last_sr, goodbye, run.now));
        }
        // Nor does it hold a stream: silent from now on, forgeries or not.
        let mut stopped = false;
        for _ in 0..60 {
            run.second(DARK);
            run.judge.report(0, false, run.now);
            run.judge.report(0xdead_beef, false, run.now);
            stopped |= run.judge.stopped();
        }
        assert!(stopped);
    }

    /// Caught answers played again prove nothing past the question's time.
    #[test]
    fn answers_played_again_keep_nothing_alive() {
        let mut run = Run::new(KeepAlive::Stop);
        run.seconds(100, ANYWAY);
        let (caught, pinged) = (run.middle, run.now);
        let stopped = (0..60).any(|_| {
            run.second(DARK);
            run.judge.report(caught, false, run.now);
            run.judge.answered(pinged);
            run.judge.stopped()
        });
        assert!(stopped);
        run.seconds(HOUR, DARK);
        run.judge.report(caught, false, run.now);
        run.judge.answered(pinged);
        run.second(DARK);
        assert!(run.judge.stopped());
        // An old goodbye does not end a stream that is answered since.
        let mut run = Run::new(KeepAlive::Stop);
        run.seconds(100, ANYWAY);
        let old = run.middle;
        run.seconds(10, ANYWAY);
        run.judge.report(old, true, run.now);
        assert_eq!(run.until_stopped(HOUR, ANYWAY), None);
    }

    /// A firewall that comes later and drops every answer: while the
    /// receiver's machine is known to be there, no stream is cut off for
    /// good.
    #[test]
    fn a_firewall_that_comes_later_does_not_end_a_right_receiver_for_good() {
        let walled = Shown {
            there: Some(true),
            ..DARK
        };
        // Only pings before: goes on without a gap.
        let mut run = Run::new(KeepAlive::Stop);
        run.seconds(
            100,
            Shown {
                reports: false,
                ..ANYWAY
            },
        );
        assert_eq!(run.until_stopped(HOUR, walled), None);
        assert_eq!(run.state, KeepAliveState::Unheard);
        // Reports before: stopped, then given the stream again.
        let mut run = Run::new(KeepAlive::Stop);
        run.seconds(100, ANYWAY);
        assert!(run.until_stopped(60, walled).is_some());
        assert_eq!(run.until_sending(HOUR, walled), Some(300));
        assert_eq!(run.until_stopped(HOUR, walled), None);
        // Strict stops as the clause says, and waits for a sign.
        let mut run = Run::new(KeepAlive::Strict);
        run.seconds(100, ANYWAY);
        assert!(run.until_stopped(60, walled).is_some());
        assert_eq!(run.until_sending(HOUR, walled), None);
    }

    #[test]
    fn watching_only_never_stops() {
        let mut run = Run::new(KeepAlive::Watch);
        run.seconds(100, ANYWAY);
        run.judge.report(run.middle, true, run.now);
        let refused = Shown {
            refuses: true,
            there: Some(false),
            ..DARK
        };
        assert_eq!(run.seconds(HOUR, refused), KeepAliveState::Unheard);
        assert_eq!(run.judge.stops(), 0);
    }

    /// Reports and pings that get lost, three in ten each way.
    #[test]
    fn a_lossy_line_does_not_stop_a_right_receiver() {
        let mut seed = 5u64;
        let mut lost = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) % 10 < 3
        };
        let mut run = Run::new(KeepAlive::Stop);
        // What the receiver heard last.
        let mut heard = 0;
        for n in 0..24 * HOUR {
            run.second(Shown {
                there: None,
                ..DARK
            });
            if n % 4 == 0 {
                if !lost() {
                    heard = run.middle;
                }
                if !lost() {
                    run.judge.report(heard, false, run.now);
                }
            }
        }
        assert_eq!(run.judge.stops(), 0);
    }
}
