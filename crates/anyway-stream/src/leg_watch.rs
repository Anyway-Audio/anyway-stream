// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a session receiving one stream on two or more legs (SMPTE ST
//! 2022-7) says of its legs: each leg falling silent and coming back,
//! later than the receiver class allows, carrying another stream, or
//! carrying other bytes; and whether the stream is protected. Plain state,
//! no I/O: it looks at the [`Merger`] at the times it is given.
//!
//! A leg's silence is said only once another leg has gone on bringing the
//! stream for the leg-silent time after it stopped: when every leg falls
//! silent together (within that time, as their delays differ) the sender
//! stopped, which the receiver tells as it does for one leg. Protection
//! is judged only while a leg is heard.

use crate::anchor::{ProtectionLoss, ReceiveEvent};
use crate::merge::{LegDisagreement, LegState, Merger, MAX_LEGS};

/// Least time between two [`ReceiveEvent::LegPayloadDiffers`] for one leg.
const PAYLOAD_SAID_EVERY_NS: i64 = 60_000_000_000;

/// A leg late beyond the class's bound is taken to be in time again once
/// its lag is under this share of the bound (so that a lag near the bound
/// is not said over and over).
const BACK_IN_TIME: f64 = 0.8;

/// A leg is said to be late beyond the bound once its lag has stayed
/// beyond it this long (200 ms): a moment's delay is not a path's, and
/// the smoothed lag has reached the path's by then.
const LATE_FOR_NS: i64 = 200_000_000;

/// How long after the first leg is heard another may take to be heard
/// before it is said never to have been (1 s): behind a switch that
/// snoops IGMP, a join on the second network commonly takes longer than
/// the leg-silent time.
const START_GRACE_NS: i64 = 1_000_000_000;

/// What a leg was last seen as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// Not heard yet, within the time a leg may take to start.
    Waiting,
    /// Heard within the leg-silent time and agreeing with the stream.
    Heard,
    /// Not heard since the stream started, for longer than that.
    NeverHeard,
    Silent,
    Disagrees,
}

#[derive(Debug, Clone, Copy)]
struct Leg {
    seen: Seen,
    /// Its silence was said ([`ReceiveEvent::LegSilent`]), with when it
    /// was last heard before it.
    silent_said: Option<i64>,
    too_late: bool,
    /// Since when its lag has been beyond the bound, before it is said.
    late_since: Option<i64>,
    /// Its counts of packets held back (another SSRC, other timestamps, a
    /// jump, another format) at the last look, to tell what it disagrees in.
    held: [u64; 4],
    /// Copies with other bytes when last said, and when.
    payload_said: u64,
    payload_said_at: Option<i64>,
    /// Since when it has been seen heard, while it is.
    heard_since: Option<i64>,
}

impl Leg {
    const NEW: Leg = Leg {
        seen: Seen::Waiting,
        silent_said: None,
        too_late: false,
        late_since: None,
        held: [0; 4],
        payload_said: 0,
        payload_said_at: None,
        heard_since: None,
    };
}

/// Watches the legs of one merged stream (see the [module](self)
/// documentation).
#[derive(Debug, Clone)]
pub(crate) struct LegWatch {
    legs: [Leg; MAX_LEGS],
    count: usize,
    /// The class's bound on the path differential, in nanoseconds.
    bound_ns: f64,
    /// When a leg was first seen heard.
    started: Option<i64>,
    protected: bool,
    /// [`ReceiveEvent::ProtectionLost`] was said and not yet restored.
    lost_said: bool,
    /// `only_here` was settled since every leg fell silent.
    settled: bool,
    /// [`ReceiveEvent::LegNotFollowed`] was said of this silence.
    refused_said: bool,
}

impl LegWatch {
    /// For `count` legs (2 to [`MAX_LEGS`]) of a stream whose receiver
    /// class allows `bound_ns` between the paths.
    pub(crate) fn new(count: usize, bound_ns: i64) -> Self {
        LegWatch {
            legs: [Leg::NEW; MAX_LEGS],
            count: count.min(MAX_LEGS),
            bound_ns: bound_ns as f64,
            started: None,
            protected: false,
            lost_said: false,
            settled: false,
            refused_said: false,
        }
    }

    /// Whether two or more legs were heard, agreeing and within the bound,
    /// at the last look.
    pub(crate) fn protected(&self) -> bool {
        self.protected
    }

    /// Looks at `merger` at local time `now_ns`, telling `say` what
    /// changed. When every leg has fallen silent it books the merger's
    /// `only_here` counts ([`Merger::settle`]), once each time.
    pub(crate) fn look(
        &mut self,
        now_ns: i64,
        merger: &mut Merger,
        mut say: impl FnMut(ReceiveEvent),
    ) {
        let grace = merger.silent_ns();
        let refused = (0..self.count).find(|&leg| merger.not_followed(leg, now_ns));
        if let Some(leg) = refused.filter(|_| !self.refused_said) {
            say(ReceiveEvent::LegNotFollowed { leg });
        }
        self.refused_said = refused.is_some();
        let mut states = [LegState::Absent; MAX_LEGS];
        for (leg, state) in states.iter_mut().enumerate().take(self.count) {
            *state = merger.leg_state(leg, now_ns);
        }
        let states = &states[..self.count];
        let heard = |state: &LegState| matches!(state, LegState::Active | LegState::Disagrees);
        if self.started.is_none() && states.iter().any(heard) {
            self.started = Some(now_ns);
        }
        let started_long_ago = self
            .started
            .is_some_and(|at| now_ns.saturating_sub(at) > grace.max(START_GRACE_NS));
        for leg in 0..self.count {
            let seen = match states[leg] {
                LegState::Absent if started_long_ago => Seen::NeverHeard,
                LegState::Absent => Seen::Waiting,
                LegState::Silent => Seen::Silent,
                LegState::Disagrees => Seen::Disagrees,
                LegState::Active => Seen::Heard,
            };
            let another_heard = states
                .iter()
                .enumerate()
                .any(|(other, state)| other != leg && heard(state));
            // Another leg went on for the leg-silent time after this one
            // stopped: a path failed, not the sender.
            let mine = merger.last_heard(leg).unwrap_or(i64::MIN);
            let outlasted = (0..self.count).any(|other| {
                other != leg
                    && merger
                        .last_heard(other)
                        .is_some_and(|at| at.saturating_sub(mine) > grace)
            });
            // Another leg has been heard again for the leg-silent time
            // (a pause of the sender is over, and this leg is not back).
            let resumed_without = (0..self.count).any(|other| {
                other != leg
                    && self.legs[other]
                        .heard_since
                        .is_some_and(|at| now_ns.saturating_sub(at) > grace)
            });
            let counts = merger.leg_counts(leg);
            let l = &mut self.legs[leg];
            // Silent while another leg is heard but has not yet outlasted
            // it: the stream's end reaching the legs at their own delays,
            // or a path failing. Judged at a later look.
            let undecided =
                seen == Seen::Silent && l.seen != Seen::Silent && another_heard && !outlasted;
            // Fallen silent with every other leg (the sender stopped), then
            // left behind when the stream came back on another: its silence
            // is a path's after all.
            // (Not a leg whose interface went: its own events said that.)
            let left_behind = seen == Seen::Silent
                && l.silent_said.is_none()
                && outlasted
                && resumed_without
                && !merger.noted_away(leg);
            if (seen != l.seen || left_behind) && !undecided {
                if let Some(since) = l.silent_said.take() {
                    say(ReceiveEvent::LegBack {
                        leg,
                        silent_ns: now_ns.saturating_sub(since),
                    });
                }
                match seen {
                    Seen::Silent if outlasted => {
                        l.silent_said = Some(merger.last_heard(leg).unwrap_or(now_ns));
                        say(ReceiveEvent::LegSilent { leg });
                    }
                    Seen::Disagrees => {
                        let held = [
                            counts.ssrc_differs,
                            counts.timestamp_differs,
                            counts.jumps_held,
                            counts.format_differs,
                        ];
                        let what = disagreement(l.held, held);
                        let playing = merger.playing_leg(leg);
                        say(ReceiveEvent::LegsDisagree { leg, playing, what });
                    }
                    _ => {}
                }
                l.seen = seen;
            }
            if l.seen != Seen::Heard {
                l.heard_since = None;
            } else if l.heard_since.is_none() {
                l.heard_since = Some(now_ns);
            }
            l.held = [
                counts.ssrc_differs,
                counts.timestamp_differs,
                counts.jumps_held,
                counts.format_differs,
            ];
            let beyond = seen == Seen::Heard && counts.lag_ns > self.bound_ns;
            if !beyond {
                l.late_since = None;
            }
            if beyond && !l.too_late {
                let since = *l.late_since.get_or_insert(now_ns);
                if now_ns.saturating_sub(since) >= LATE_FOR_NS {
                    l.too_late = true;
                    say(ReceiveEvent::LegTooLate {
                        leg,
                        behind_ns: counts.lag_ns as i64,
                    });
                }
            } else if l.too_late
                && seen == Seen::Heard
                && another_heard
                && counts.lag_ns < self.bound_ns * BACK_IN_TIME
            {
                // In time again behind another leg. (Alone, a leg is the
                // stream and lags nothing: that is no news of its path.)
                l.too_late = false;
            }
            if counts.payload_differs > l.payload_said
                && l.payload_said_at
                    .is_none_or(|at| now_ns.saturating_sub(at) >= PAYLOAD_SAID_EVERY_NS)
            {
                l.payload_said = counts.payload_differs;
                l.payload_said_at = Some(now_ns);
                say(ReceiveEvent::LegPayloadDiffers {
                    leg,
                    copies: counts.payload_differs,
                });
            }
        }
        if !states.iter().any(heard) {
            // The sender stopped, or every path did: nothing to judge
            // protection by. Settle the counts once.
            if !self.settled && self.started.is_some() {
                merger.settle();
                self.settled = true;
            }
            return;
        }
        self.settled = false;
        // Heard but held back for another stream, not yet found to
        // disagree, a leg repairs nothing: it does not protect.
        let good = self.legs[..self.count]
            .iter()
            .enumerate()
            .filter(|(leg, l)| l.seen == Seen::Heard && !l.too_late && !merger.held_back(*leg))
            .count();
        self.protected = good >= 2;
        if self.protected {
            if self.lost_said {
                self.lost_said = false;
                say(ReceiveEvent::ProtectionRestored);
            }
        } else if !self.lost_said {
            let why = self.legs[..self.count]
                .iter()
                .enumerate()
                .find_map(|(leg, l)| {
                    let reason = match l.seen {
                        Seen::NeverHeard => ProtectionLoss::NeverHeard,
                        // Said once its silence is (see `left_behind`).
                        Seen::Silent if l.silent_said.is_some() => ProtectionLoss::Silent,
                        Seen::Silent => return None,
                        Seen::Disagrees => ProtectionLoss::Disagrees,
                        Seen::Heard if l.too_late => ProtectionLoss::TooLate,
                        Seen::Heard | Seen::Waiting => return None,
                    };
                    Some((leg, reason))
                });
            if let Some((leg, reason)) = why {
                self.lost_said = true;
                say(ReceiveEvent::ProtectionLost { leg, reason });
            }
        }
    }
}

/// What a leg held back disagrees in: the count that grew most since
/// `before`, or, if none grew, the largest.
fn disagreement(before: [u64; 4], now: [u64; 4]) -> LegDisagreement {
    const WHAT: [LegDisagreement; 4] = [
        LegDisagreement::Ssrc,
        LegDisagreement::Timestamps,
        LegDisagreement::Jump,
        LegDisagreement::Format,
    ];
    let grew = [0, 1, 2, 3].map(|i| now[i].saturating_sub(before[i]));
    let by = if grew.iter().any(|&g| g > 0) {
        grew
    } else {
        now
    };
    let most = (0..4).max_by_key(|&i| (by[i], 4 - i)).unwrap_or(0);
    WHAT[most]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{Disagreement, MergeConfig, ReceiverClass};
    use anyway_stream_proto::rtp::{RtpHeader, HEADER_LEN};

    const MS: i64 = 1_000_000;

    fn merger() -> Merger {
        Merger::new(MergeConfig {
            legs: 2,
            class: ReceiverClass::A,
            hbr: false,
            sample_rate: 48_000,
            payload_type: 96,
            encoding: anyway_stream_proto::pcm::Encoding::L24,
            channels: 2,
            packet_frames: 48,
            ring_frames: 32_768,
            on_disagreement: Disagreement::FirstWins,
        })
    }

    fn packet(ssrc: u32, i: u32, fill: u8) -> Vec<u8> {
        let mut buf = vec![fill; HEADER_LEN + 48 * 6];
        RtpHeader {
            marker: false,
            payload_type: 96,
            sequence: i as u16,
            timestamp: i * 48,
            ssrc,
        }
        .write(&mut buf);
        buf
    }

    /// Runs packets 0..n at 1 ms, leg 0 at `delay[0]` and leg 1 at
    /// `delay[1]` ms, each leg's packet `i` kept if `keep(leg, i)` and
    /// made by `make(leg, i)`; looks every millisecond. The events said.
    fn run(
        n: u32,
        delay: [i64; 2],
        keep: impl Fn(usize, u32) -> bool,
        make: impl Fn(usize, u32) -> Vec<u8>,
    ) -> (Vec<ReceiveEvent>, LegWatch, Merger) {
        let mut m = merger();
        let mut watch = LegWatch::new(2, ReceiverClass::A.pd_bound_ns(false));
        let mut events = Vec::new();
        let mut arrivals: Vec<(i64, usize, u32)> = (0..2)
            .flat_map(|leg| (0..n).map(move |i| (i as i64 * MS + delay[leg] * MS, leg, i)))
            .filter(|&(_, leg, i)| keep(leg, i))
            .collect();
        arrivals.sort();
        let end = arrivals.last().map_or(0, |a| a.0) + 200 * MS;
        let mut next = 0;
        let mut now = 0;
        while now <= end {
            while next < arrivals.len() && arrivals[next].0 <= now {
                let (at, leg, i) = arrivals[next];
                m.offer(leg, &make(leg, i), at);
                next += 1;
            }
            watch.look(now, &mut m, |e| events.push(e));
            now += MS;
        }
        (events, watch, m)
    }

    #[test]
    fn a_leg_cut_and_back_is_said_in_order_and_the_stream_stops_quietly() {
        let (events, _, m) = run(
            3_000,
            [0, 9],
            |leg, i| leg == 1 || !(1_000..2_000).contains(&i),
            |_, i| packet(1, i, 0),
        );
        assert_eq!(
            events,
            [
                ReceiveEvent::LegSilent { leg: 0 },
                ReceiveEvent::ProtectionLost {
                    leg: 0,
                    reason: ProtectionLoss::Silent
                },
                ReceiveEvent::LegBack {
                    leg: 0,
                    silent_ns: 1_001 * MS
                },
                ReceiveEvent::ProtectionRestored,
            ]
        );
        // The stream's end is no leg's silence; settled once it stopped.
        let c = m.leg_counts(0);
        assert_eq!((c.lost, c.silent), (0, 1_000));
        assert_eq!(m.leg_counts(1).only_here, 1_000);
    }

    #[test]
    fn a_leg_never_heard_then_starting() {
        // Heard within the start's grace: nothing said.
        let (events, _, _) = run(
            1_000,
            [0, 0],
            |leg, i| leg == 0 || i >= 800,
            |_, i| packet(1, i, 0),
        );
        assert!(events.is_empty(), "{events:?}");
        let (events, _, _) = run(
            3_000,
            [0, 0],
            |leg, i| leg == 0 || i >= 2_000,
            |_, i| packet(1, i, 0),
        );
        assert_eq!(
            events,
            [
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::NeverHeard
                },
                ReceiveEvent::ProtectionRestored,
            ]
        );
    }

    /// Both legs stop (the sender paused), and the stream comes back on
    /// one only: the other's silence is said then.
    #[test]
    fn a_leg_left_behind_after_a_pause_is_said_silent() {
        let (events, _, _) = run(
            3_000,
            [0, 2],
            |leg, i| i < 1_000 || (leg == 0 && i >= 1_500),
            |_, i| packet(1, i, 0),
        );
        assert_eq!(
            events,
            [
                ReceiveEvent::LegSilent { leg: 1 },
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::Silent
                },
            ]
        );
    }

    #[test]
    fn a_leg_later_than_the_class_is_said_and_does_not_protect() {
        let (events, watch, _) = run(500, [0, 15], |_, _| true, |_, i| packet(1, i, 0));
        // Judged while the stream ran; it has stopped since.
        assert!(
            matches!(
                events.as_slice(),
                [
                    ReceiveEvent::LegTooLate { leg: 1, behind_ns },
                    ReceiveEvent::ProtectionLost {
                        leg: 1,
                        reason: ProtectionLoss::TooLate
                    },
                ] if (14 * MS..16 * MS).contains(behind_ns)
            ),
            "{events:?}"
        );
        assert!(!watch.protected());
        // Within the bound: protected, nothing said.
        let (events, watch, _) = run(500, [0, 9], |_, _| true, |_, i| packet(1, i, 0));
        assert!(events.is_empty(), "{events:?}");
        assert!(watch.protected());
    }

    #[test]
    fn a_leg_on_another_ssrc_disagrees_within_a_second() {
        let (events, _, _) = run(
            1_500,
            [0, 1],
            |_, _| true,
            |leg, i| packet(if leg == 0 { 1 } else { 2 }, i, 0),
        );
        // Heard, it protects until it is found to disagree.
        assert_eq!(
            events,
            [
                ReceiveEvent::LegsDisagree {
                    leg: 1,
                    playing: 0,
                    what: LegDisagreement::Ssrc
                },
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::Disagrees
                },
            ]
        );
    }

    #[test]
    fn copies_with_other_bytes_are_said_once_a_minute() {
        let (events, _, _) = run(
            1_000,
            [0, 1],
            |_, _| true,
            |leg, i| packet(1, i, if leg == 1 && i % 100 == 0 { 9 } else { 0 }),
        );
        assert_eq!(
            events,
            [ReceiveEvent::LegPayloadDiffers { leg: 1, copies: 1 }]
        );
    }

    #[test]
    fn what_a_leg_disagrees_in_is_what_grew_most() {
        assert_eq!(
            disagreement([0, 0, 0, 0], [3, 5, 0, 0]),
            LegDisagreement::Timestamps
        );
        assert_eq!(
            disagreement([3, 0, 0, 0], [4, 0, 0, 0]),
            LegDisagreement::Ssrc
        );
        assert_eq!(
            disagreement([0, 5, 2, 0], [0, 5, 9, 0]),
            LegDisagreement::Jump
        );
        assert_eq!(
            disagreement([0, 5, 2, 1], [0, 5, 2, 9]),
            LegDisagreement::Format
        );
        assert_eq!(
            disagreement([1, 1, 1, 0], [1, 1, 1, 0]),
            LegDisagreement::Ssrc
        );
    }
}
