// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Stops a stream the line cannot carry.
//!
//! PCM has one rate. On a line that carries less, sending on only fills
//! queues, for this stream and everyone else's traffic. So the sender
//! compares what it sent with what the other end says arrived, second by
//! second. When less than nine tenths arrived in each of five seconds in a
//! row, it stops, says why, and tries again after 30 s, then after twice as
//! long each time, up to ten minutes. A minute of good running forgets that.
//!
//! A second in which the other end's port was crowded is left out. What is
//! missing then may have been lost at the port, to datagrams from others: a
//! line that is not full must not be left unused for minutes because of them.
//!
//! This stands in for RFC 8083's circuit breakers. Its congestion breaker
//! (section 4.3) compares the rate with what TCP would reach, which a
//! stream with repaired loss passes on many good lines; this one judges
//! only what the line delivered. Its other cases are covered by the link's
//! own rule that nothing is sent once the other end has been silent for
//! 30 s (see [`crate::session`]).

use crate::SECOND;

const LOW_SECONDS: u8 = 5;
const FIRST_REST_NS: i64 = 30 * SECOND;
const LONGEST_REST_NS: i64 = 600 * SECOND;
const FORGET_AFTER_NS: i64 = 60 * SECOND;

/// See the module's text.
#[derive(Debug, Clone, Default)]
pub struct Breaker {
    /// The counts at the start of the second being judged: when, sent and
    /// arrived.
    from: Option<(i64, u32, u32)>,
    low: u8,
    /// The share that arrived in the last low seconds, in percent.
    share: u8,
    resting_until: Option<i64>,
    rests: u32,
    running_since: Option<i64>,
}

impl Breaker {
    /// A breaker that lets the stream run.
    pub fn new() -> Breaker {
        Breaker::default()
    }

    /// Begins to judge afresh: a new link, or a new far end.
    pub fn reset(&mut self) {
        *self = Breaker::default();
    }

    /// Whether the stream may be sent now.
    pub fn may_send(&mut self, now_ns: i64) -> bool {
        match self.resting_until {
            Some(until) if now_ns < until => false,
            Some(_) => {
                self.resting_until = None;
                self.from = None;
                self.low = 0;
                self.running_since = Some(now_ns);
                true
            }
            None => true,
        }
    }

    /// While it rests: when it tries again, and the percentage of the
    /// stream that arrived before.
    pub fn resting(&self) -> Option<(i64, u8)> {
        self.resting_until.map(|until| (until, self.share))
    }

    /// Takes a report: packets sent and arrived so far, copies included,
    /// both modulo 2^32, and whether the other end's port is crowded
    /// ([`crate::wire::Report::crowded`]). True when the stream must stop
    /// now.
    pub fn report(&mut self, now_ns: i64, sent: u32, arrived: u32, crowded: bool) -> bool {
        if self.resting_until.is_some() {
            return false;
        }
        if crowded {
            // Judged from here on, once it is over.
            self.from = Some((now_ns, sent, arrived));
            return false;
        }
        let since = *self.running_since.get_or_insert(now_ns);
        if self.rests > 0 && self.low == 0 && now_ns - since >= FORGET_AFTER_NS {
            self.rests = 0;
        }
        let Some((from, sent_then, arrived_then)) = self.from else {
            self.from = Some((now_ns, sent, arrived));
            return false;
        };
        if now_ns - from < SECOND {
            return false;
        }
        self.from = Some((now_ns, sent, arrived));
        let sent = sent.wrapping_sub(sent_then) as u64;
        let arrived = (arrived.wrapping_sub(arrived_then) as u64).min(sent);
        if sent < 20 || arrived * 10 >= sent * 9 {
            self.low = 0;
            return false;
        }
        self.low += 1;
        self.share = (arrived * 100 / sent) as u8;
        if self.low < LOW_SECONDS {
            return false;
        }
        let rest = (FIRST_REST_NS << self.rests.min(8)).min(LONGEST_REST_NS);
        self.rests += 1;
        self.resting_until = Some(now_ns + rest);
        self.running_since = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MS;

    /// Runs a stream of 1000 packets a second, reports five times a second;
    /// the seconds at which it stopped.
    fn run(
        breaker: &mut Breaker,
        from: i64,
        to: i64,
        share: impl Fn(i64) -> f64,
    ) -> std::vec::Vec<i64> {
        let mut stops = std::vec::Vec::new();
        let (mut sent, mut arrived) = (u32::MAX - 5_000, u32::MAX - 9_000);
        for tick in from * 5..to * 5 {
            let now = tick * 200 * MS;
            if breaker.may_send(now) {
                sent = sent.wrapping_add(200);
                arrived = arrived.wrapping_add((200.0 * share(tick / 5)) as u32);
            }
            if breaker.report(now, sent, arrived, false) {
                stops.push(tick / 5);
            }
        }
        stops
    }

    #[test]
    fn half_the_rate_stops_it_in_under_ten_seconds() {
        let mut breaker = Breaker::new();
        let stops = run(&mut breaker, 0, 40, |s| if s < 20 { 1.0 } else { 0.5 });
        assert_eq!(stops.len(), 1);
        assert!((24..=27).contains(&stops[0]), "{stops:?}");
        assert_eq!(breaker.resting().unwrap().1, 50);
    }

    #[test]
    fn what_a_crowded_port_loses_is_not_held_against_the_line() {
        let mut breaker = Breaker::new();
        let (mut sent, mut arrived) = (0, 0);
        for tick in 0..300 {
            sent += 200;
            arrived += 12;
            assert!(!breaker.report(tick * 200 * MS, sent, arrived, true));
        }
        // And once it is over, a full line still is.
        let mut stopped = None;
        for tick in 300..400 {
            sent += 200;
            arrived += 100;
            if breaker.report(tick * 200 * MS, sent, arrived, false) {
                stopped = stopped.or(Some((tick - 300) / 5));
            }
        }
        assert!(stopped.is_some_and(|seconds| seconds <= 6), "{stopped:?}");
    }

    #[test]
    fn it_tries_again_each_time_later() {
        let mut breaker = Breaker::new();
        let stops = run(&mut breaker, 0, 3000, |_| 0.5);
        let rests: std::vec::Vec<i64> = stops.windows(2).map(|w| w[1] - w[0]).collect();
        for (rest, expected) in rests.iter().zip([30, 60, 120, 240, 480, 600, 600]) {
            assert!((expected..expected + 9).contains(rest), "{rests:?}");
        }
    }

    #[test]
    fn a_line_that_recovers_is_used_again_and_forgiven() {
        let mut breaker = Breaker::new();
        let bad = |s: i64| s < 20 || (400..420).contains(&s);
        let stops = run(&mut breaker, 0, 500, |s| if bad(s) { 0.5 } else { 1.0 });
        assert_eq!(stops.len(), 2);
        // The second rest is the first one's length again.
        assert_eq!(breaker.resting(), None);
        assert!(breaker.may_send(500 * SECOND));
    }

    #[test]
    fn loss_that_can_be_repaired_and_short_cuts_do_not_stop_it() {
        let mut breaker = Breaker::new();
        assert!(run(&mut breaker, 0, 100, |_| 0.92).is_empty());
        let mut breaker = Breaker::new();
        assert!(run(&mut breaker, 0, 100, |s| if s % 6 < 3 { 0.0 } else { 1.0 }).is_empty());
    }
}
