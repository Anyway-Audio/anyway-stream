// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The rules of the keep-alive, with no I/O. All of them:
//!
//! 1. **Signs.** An answered report says that a receiver is there. An
//!    answered ping says that its machine is; so does the ARP table, for a
//!    machine that never answered a ping, and never for strict. Each counts
//!    from when it was *asked for*, so a late or repeated answer proves
//!    nothing new. A refusal says that the port was closed then. That none
//!    comes says nothing: a machine sends about one a second, for all its
//!    ports together, and one that is off sends none.
//! 2. **A receiver ends, the stream need not.** After a goodbye (5 s), or
//!    45 s without a report, that receiver is forgotten. The stream goes on
//!    if the machine is there and the port was not refused just now: another
//!    receiver may have it. It is then *on trial* for a minute: one
//!    refusal ends it.
//! 3. **Stops.** Refusals over 30 s that no report contradicts; one refusal
//!    on trial; nobody has the address for 7 s, and nothing was answered
//!    since; everything that was heard is silent for 45 s. Never heard:
//!    strict only.
//! 4. **Goes on** at a report asked for after the stop, at once. At any sign
//!    of the machine, if only the machine was missing and the port was not
//!    refused: at once too, on trial, so that many streams come back
//!    together after one fault. Else at a look: 3.5 s of silent packets, 20
//!    a second, none refused, and a ping answered that was asked for at its
//!    end. A look begins only when a sign is newer than the stop, the last
//!    refusal and the last look, and a report had a second to be answered
//!    since. Then on trial, as in 2.
//! 5. **Patience.** A look that is refused ends at once, and the next waits
//!    longer (2 s, up to 10); after a trial that is refused, 8 s, doubled
//!    each time up to a minute. Streams of this process to one machine
//!    look in turn, and hold their reports back meanwhile, so that the
//!    refusals go to the one that looks.
//! 6. **Not decided** is: go on, and say so, as long as the machine shows
//!    any sign, or never did. So a machine that never says that a port is
//!    closed is sent to on and on; and one that only ARP shows is on trial
//!    once more after it was switched off, until the table forgets it.

use super::{KeepAlive, KeepAliveState, StopReason};

const S: i64 = 1_000_000_000;

/// Rule 2 and 3: silence. AES67-2023 6.3 gives 60 s; the rest is for what
/// finds it. With 3 in 10 lost each way it is reached about once a day; the
/// pings carry the stream then.
const SILENCE_NS: i64 = 45 * S;
/// Strict: a receiver never heard is waited for this long.
const NEVER_HEARD_NS: i64 = 55 * S;
/// Nothing heard for this long from the start: it is said.
const UNHEARD_NS: i64 = 15 * S;
const REFUSED_NS: i64 = 30 * S;
/// Two refusals no further apart belong to one closed port. For one stream:
/// a receiver that is started again a minute later is refused for a moment
/// each time, and that is no closed port.
const REFUSAL_GAP_NS: i64 = 30 * S;
/// And for each of many that are refused: a machine sends one refusal a
/// second for all its ports, so each of `n` closed ones has one every `n`
/// seconds, by chance. In 50 waits, one is longer than four times that.
const REFUSAL_GAP_EACH_NS: i64 = 4 * S;
/// A refusal this young says that the port is closed now.
const JUST_REFUSED_NS: i64 = 5 * S / 2;
const GOODBYE_NS: i64 = 5 * S;
const ABSENT_NS: i64 = 7 * S;
const TRIAL_NS: i64 = 60 * S;
const LOOK_NS: i64 = 7 * S / 2;
/// Packets that have to leave in a look: half of what is due.
const LOOK_PACKETS: u32 = 35;
/// While stopped, the receiver is asked this often, and the first look.
pub(super) const ASK_NS: i64 = 2 * S;
const LOOK_WAIT_MOST_NS: i64 = 10 * S;
const TRIAL_WAIT_NS: i64 = 8 * S;
const TRIAL_WAIT_MOST_NS: i64 = 60 * S;
/// How old a sign that the machine is there may be to count as "now".
const FRESH_NS: i64 = 12 * S;
/// Between two looks at one machine.
const REST_NS: i64 = S;

/// The sender's own reports that an answer may name.
const REPORTS_KEPT: usize = 16;

/// What the streams of this process know together of one machine they send
/// to from one interface.
#[derive(Debug, Default)]
pub(super) struct Machine {
    /// When the newest ping it answered was sent.
    pinged: Option<i64>,
    /// The stream that looks, and since when; and when the last look ended.
    look: Option<(u64, i64)>,
    rested: Option<i64>,
    /// The streams that want to look, and when each last did.
    waiting: Vec<(u64, Option<i64>)>,
    /// The streams of this process to it.
    streams: i64,
    /// Those of them that it refused lately, and when last.
    refused: Vec<(u64, i64)>,
}

impl Machine {
    pub(super) fn joined(&mut self) {
        self.streams += 1;
    }

    /// The stream `id` has ended.
    pub(super) fn left(&mut self, id: u64) {
        self.streams -= 1;
        self.refused.retain(|(other, _)| *other != id);
    }

    #[cfg(test)]
    pub(super) fn streams(&self) -> i64 {
        self.streams
    }

    /// Two refusals no further apart belong to one closed port. It goes by
    /// the streams refused, not by all: of many, one whose receiver is
    /// started again now and then is refused as rarely as if it were alone.
    fn refusal_gap(&self) -> i64 {
        Self::gap_of(self.refused.len() as i64)
    }

    fn gap_of(streams: i64) -> i64 {
        REFUSAL_GAP_NS.max(streams * REFUSAL_GAP_EACH_NS)
    }

    /// The stream `id` was refused at `now`.
    fn refused(&mut self, id: u64, now: i64) {
        // As long as the gap can be: all of them may be closed.
        let most = Self::gap_of(self.streams);
        self.refused
            .retain(|(other, at)| *other != id && now - at <= most);
        self.refused.push((id, now));
    }

    pub(super) fn answered(&mut self, asked: i64) {
        self.pinged = self.pinged.max(Some(asked));
    }

    /// Whether a stream looks now: nothing else is sent there that may be
    /// refused. (One that broke off without a word does not count.)
    pub(super) fn looked_at(&self, now: i64) -> bool {
        self.look
            .is_some_and(|(_, since)| now - since < 3 * LOOK_NS)
    }

    /// Whether the stream `id`, which last looked at `last`, may now: the
    /// one that waited longest is first.
    fn may_look(&mut self, id: u64, last: Option<i64>, now: i64) -> bool {
        if !self.waiting.iter().any(|(other, _)| *other == id) {
            self.waiting.push((id, last));
        }
        let first = self.waiting.iter().min_by_key(|(id, last)| (*last, *id));
        let turn = first.is_some_and(|(first, _)| *first == id);
        let rested = self.rested.is_none_or(|at| now - at >= REST_NS);
        if self.looked_at(now) || !turn || !rested {
            return false;
        }
        self.waiting.retain(|(other, _)| *other != id);
        self.look = Some((id, now));
        true
    }

    /// The stream `id` looks and waits no more.
    pub(super) fn leave(&mut self, id: u64, now: i64) {
        self.waiting.retain(|(other, _)| *other != id);
        if self.look.is_some_and(|(looking, _)| looking == id) {
            self.look = None;
            self.rested = Some(now);
        }
    }
}

/// What the sending thread does with the packets due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sending {
    All,
    /// A silent one every 50 ms.
    Look,
    None,
}

/// What the keep-alive knows of one stream's receiver. Every time is given
/// from outside, in nanoseconds of one clock, and none before the last.
#[derive(Debug)]
pub(super) struct Judge {
    id: u64,
    policy: KeepAlive,
    /// The reports sent: the middle of each one's NTP time, and when.
    sent: [(u32, i64); REPORTS_KEPT],
    next_sent: usize,
    /// Sending since.
    since: i64,
    /// No silence is older: time in which this machine itself stood still
    /// or had no network is not the receiver's silence.
    floor: i64,
    /// When the newest report of ours that a receiver answered was sent.
    reported: Option<i64>,
    /// When the ARP table last had the address, and since when not.
    present: Option<i64>,
    absent_since: Option<i64>,
    /// The first and the last refusal of the port, in one run.
    refused: Option<(i64, i64)>,
    goodbye: Option<i64>,
    /// On trial since.
    trial: Option<i64>,
    trial_wait: i64,
    /// After a trial that was refused: when the next look may begin.
    waits_until: Option<i64>,
    stopped: Option<(StopReason, i64)>,
    /// The look under way: since when, and the packets sent before it.
    look: Option<(i64, u32)>,
    last_look: Option<i64>,
    /// While stopped: since when a sign says that it may be worth a look.
    hopeful: Option<i64>,
    next_look: i64,
    look_wait: i64,
    stops: u64,
}

impl Judge {
    /// `id` tells the streams of a process apart.
    pub(super) fn new(id: u64, policy: KeepAlive, now: i64) -> Judge {
        Judge {
            id,
            policy,
            sent: [(0, i64::MIN); REPORTS_KEPT],
            next_sent: 0,
            since: now,
            floor: now,
            reported: None,
            present: None,
            absent_since: None,
            refused: None,
            goodbye: None,
            trial: None,
            trial_wait: TRIAL_WAIT_NS,
            waits_until: None,
            stopped: None,
            look: None,
            last_look: None,
            hopeful: None,
            next_look: now,
            look_wait: ASK_NS,
            stops: 0,
        }
    }

    /// A sender report left at `now`; `middle` is what an answer repeats.
    pub(super) fn report_sent(&mut self, middle: u32, now: i64) {
        self.sent[self.next_sent] = (middle, now);
        self.next_sent = (self.next_sent + 1) % REPORTS_KEPT;
    }

    /// A report on the stream came, naming `last_sr`, with a goodbye or
    /// not. Whether whoever wrote it saw a report of ours: one that did not
    /// is no sign, neither of life nor of the end, as anybody can write it.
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
        // The port was open after all.
        if self.refused.is_some_and(|(first, _)| asked > first) {
            self.refused = None;
        }
        true
    }

    /// Its machine said at `now` that nothing listens on the port.
    pub(super) fn refused(&mut self, machine: &mut Machine, now: i64) {
        machine.refused(self.id, now);
        self.refused = match self.refused {
            Some((first, last)) if now - last <= machine.refusal_gap() => Some((first, now)),
            _ => Some((now, now)),
        };
    }

    /// Whether anybody on the network the stream leaves by has the
    /// address, as the system says at `now`; `None`: it does not say.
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

    /// This machine stood still, or had no network, until `now`.
    pub(super) fn stood_still(&mut self, now: i64) {
        self.floor = now;
        self.absent_since = None;
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// While stopped after a wrong trial: when the port is looked at next.
    pub(super) fn waits_until(&self, now: i64) -> Option<i64> {
        self.waits_until.filter(|at| self.stopped() && *at > now)
    }

    /// Reports that left, up to those kept.
    #[cfg(test)]
    pub(super) fn reports_sent(&self) -> usize {
        self.sent.iter().filter(|(_, at)| *at != i64::MIN).count()
    }

    /// Whether the receiver said goodbye, and another may come.
    pub(super) fn doubtful(&self) -> bool {
        self.goodbye.is_some()
    }

    pub(super) fn stops(&self) -> u64 {
        self.stops
    }

    /// The newest sign of life: a report or a ping answered.
    pub(super) fn last_sign(&self, machine: &Machine) -> Option<i64> {
        self.reported.max(machine.pinged)
    }

    fn strict(&self) -> bool {
        self.policy == KeepAlive::Strict
    }

    /// Whether a sign asked for at `at` is `most` old or younger.
    fn within(&self, at: Option<i64>, most: i64, now: i64) -> bool {
        at.is_some_and(|at| now - at.max(self.floor) < most)
    }

    /// Whether the ARP table is a sign of this machine: it answers no pings,
    /// or this one may not ping.
    fn by_arp(&self, machine: &Machine) -> bool {
        !self.strict() && machine.pinged.is_none()
    }

    /// Whether the machine is there now, as far as anything shows (rule 6).
    fn here(&self, machine: &Machine, now: i64) -> bool {
        self.absent_since.is_none()
            && (self.within(machine.pinged, FRESH_NS, now)
                || !self.strict() && self.within(self.present, FRESH_NS, now))
    }

    fn just_refused(&self, now: i64) -> bool {
        self.refused
            .is_some_and(|(_, last)| now - last < JUST_REFUSED_NS)
    }

    /// Rule 2: the receiver is gone. Whether the stream goes on, on trial.
    fn next_receiver(&mut self, machine: &Machine, now: i64) -> bool {
        self.reported = None;
        // A ping as old as the silence allowed will do: if nothing follows
        // it, that ends the stream.
        let there = self.here(machine, now)
            || self.absent_since.is_none() && self.within(machine.pinged, SILENCE_NS, now);
        let open = there && !self.just_refused(now);
        if open {
            self.trial = Some(now);
        }
        open
    }

    /// Rule 3: why the stream is to stop at `now`, if it is.
    fn end(&mut self, machine: &Machine, now: i64) -> Option<StopReason> {
        if let Some(at) = self.goodbye {
            // One of the same moment too: it left after the goodbye came.
            if self.reported.is_some_and(|r| r >= at) {
                self.goodbye = None;
            } else if now - at >= GOODBYE_NS {
                self.goodbye = None;
                if !self.next_receiver(machine, now) {
                    return Some(StopReason::Goodbye);
                }
            }
        }
        if let Some(at) = self.trial {
            if self.reported.is_some_and(|r| r > at) || now - at >= TRIAL_NS {
                self.trial = None;
                self.trial_wait = TRIAL_WAIT_NS;
            } else if self.refused.is_some_and(|(_, last)| last > at) {
                self.next_look = now + self.trial_wait;
                self.waits_until = Some(self.next_look);
                self.trial_wait = (2 * self.trial_wait).min(TRIAL_WAIT_MOST_NS);
                return Some(StopReason::Refused);
            }
        }
        if let Some((first, last)) = self.refused {
            if last - first >= REFUSED_NS && now - last <= machine.refusal_gap() {
                return Some(StopReason::Refused);
            }
        }
        if let Some(at) = self.absent_since {
            let heard = self.reported.max(machine.pinged).is_some_and(|s| s > at);
            if now - at >= ABSENT_NS && !heard {
                return Some(StopReason::Absent);
            }
        }
        if self.reported.is_some() && !self.within(self.reported, SILENCE_NS, now) {
            let refused = self.just_refused(now);
            if !self.next_receiver(machine, now) {
                return Some(match refused {
                    true => StopReason::Refused,
                    false => StopReason::Silent,
                });
            }
        }
        if self.reported.is_none() {
            let heard = machine.pinged.is_some();
            let silent = !self.within(machine.pinged, SILENCE_NS, now);
            if heard && silent && !self.here(machine, now) {
                return Some(StopReason::Silent);
            }
            if !heard && self.strict() && !self.within(Some(self.since), NEVER_HEARD_NS, now) {
                return Some(StopReason::NeverHeard);
            }
        }
        None
    }

    /// Whether the machine showed itself after `at`.
    fn sign_since(&self, machine: &Machine, at: i64) -> bool {
        machine.pinged > Some(at) || self.by_arp(machine) && self.present > Some(at)
    }

    fn go_on(&mut self, machine: &mut Machine, now: i64, trial: bool) {
        machine.leave(self.id, now);
        self.stopped = None;
        self.look = None;
        self.hopeful = None;
        self.look_wait = ASK_NS;
        self.waits_until = None;
        self.since = now;
        self.refused = None;
        self.absent_since = None;
        if trial {
            self.reported = None;
            self.trial = Some(now);
        }
    }

    /// Rules 4 and 5: the stream has been stopped for `why` since `at`, and
    /// `packets` of it left so far.
    fn look(
        &mut self,
        machine: &mut Machine,
        (why, at): (StopReason, i64),
        packets: u32,
        now: i64,
    ) {
        if self.reported.is_some_and(|r| r > at) {
            self.go_on(machine, now, false);
            return;
        }
        let missing = matches!(why, StopReason::Absent | StopReason::Silent);
        let unrefused = self.refused.is_none_or(|(_, last)| last < at - TRIAL_NS);
        if missing && unrefused && self.sign_since(machine, at) && self.here(machine, now) {
            self.go_on(machine, now, true);
            return;
        }
        let refused = self.refused.map_or(i64::MIN, |(_, last)| last);
        let Some((since, before)) = self.look else {
            // Newer than the last look, too: one that ended without a sign
            // may have found the machine off.
            let known = at.max(refused).max(self.last_look.unwrap_or(at));
            let sign = self.sign_since(machine, known) && self.here(machine, now);
            self.hopeful = sign.then(|| self.hopeful.unwrap_or(now));
            // One that reports is found quicker than by a look.
            let asked = self.hopeful.is_some_and(|hopeful| {
                let since = |at: i64| at >= hopeful && now - at >= S;
                self.sent
                    .iter()
                    .any(|(_, at)| *at != i64::MIN && since(*at))
            });
            if now >= self.next_look && asked && machine.may_look(self.id, self.last_look, now) {
                self.look = Some((now, packets));
                self.last_look = Some(now);
            } else if !sign {
                machine.leave(self.id, now);
            }
            return;
        };
        let done = now - since >= LOOK_NS
            && packets.wrapping_sub(before) >= LOOK_PACKETS
            && self.sign_since(machine, since + LOOK_NS - S / 2);
        if refused > since || !done && now - since >= 2 * LOOK_NS {
            machine.leave(self.id, now);
            self.look = None;
            self.next_look = now + self.look_wait;
            self.look_wait = (2 * self.look_wait).min(LOOK_WAIT_MOST_NS);
        } else if done {
            self.go_on(machine, now, true);
        }
    }

    /// Judges by what is known at `now`: the state, and what is sent.
    /// `packets` of the stream left so far.
    pub(super) fn judge(
        &mut self,
        machine: &mut Machine,
        packets: u32,
        now: i64,
    ) -> (KeepAliveState, Sending) {
        if self.policy == KeepAlive::Watch {
            // Only whose signs count: nothing stops, nothing is on trial.
            if self.goodbye.is_some_and(|at| now - at >= GOODBYE_NS) {
                let ended = self.goodbye.take();
                self.reported = self.reported.filter(|r| Some(*r) >= ended);
            }
            return (self.sending(machine, now), Sending::All);
        }
        match self.stopped {
            None => {
                if let Some(why) = self.end(machine, now) {
                    self.stopped = Some((why, now));
                    self.stops += 1;
                    self.trial = None;
                    self.goodbye = None;
                    self.hopeful = None;
                    self.next_look = self.next_look.max(now + ASK_NS);
                }
            }
            Some(stopped) => self.look(machine, stopped, packets, now),
        }
        match (self.stopped, self.look) {
            (None, _) => (self.sending(machine, now), Sending::All),
            (Some((why, _)), Some(_)) => (KeepAliveState::Stopped(why), Sending::Look),
            (Some((why, _)), None) => (KeepAliveState::Stopped(why), Sending::None),
        }
    }

    fn sending(&self, machine: &Machine, now: i64) -> KeepAliveState {
        if self.within(self.reported, SILENCE_NS, now) {
            KeepAliveState::Reporting
        } else if self.within(machine.pinged, SILENCE_NS, now) {
            KeepAliveState::MachineOnly
        } else if self.within(Some(self.since), UNHEARD_NS, now) {
            KeepAliveState::Listening
        } else {
            KeepAliveState::Unheard
        }
    }
}

#[cfg(test)]
mod tests;
