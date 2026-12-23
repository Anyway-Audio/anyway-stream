// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When the plug-in looks at who is at the Mac's screen, when it cuts off
//! the user its memory's name went to, and the lease that bounds how long
//! the audio path serves that user without a fresh look: the rule alone,
//! with no clock and no system call of its own, so it is tested with a
//! fake clock (and on Linux too).
//!
//! The plug-in keeps one `ConsoleGuard` behind its access lock. A grant
//! (the name given to a uid), configd's notification and each ticker wake
//! go through it; it answers whether to rotate the memory. A look at the
//! console is a closure the guard calls only when its rule says to look.
//! Times are nanoseconds of one monotonic clock, from any origin.
//!
//! The rule:
//!
//! - While the name is out, every ticker wake looks, and so does every
//!   notification from configd. Nothing counts wakes: a timer the system
//!   lets slip makes the looks later, never rarer than the wakes.
//! - A look that answers another uid (the login window's 0 too) rotates
//!   at once; unknown answers rotate only once they have lasted 1 s by the
//!   clock ([`UNKNOWN_FOR_A_CHANGE_NS`]), so a short blip does not cut off
//!   the rightful user.
//! - The lease: the time of the last successful look that confirmed the
//!   user the name went to: a ticker wake's, configd's notification's or
//!   a request's (the grant counts as one). Nothing else renews it. While the name is out and
//!   that is [`LEASE_NS`] old or older, the audio path moves no audio to
//!   or from the memory (`may_pass` is false). So however late the looks
//!   come, the old user's engine hears and feeds the card for at most
//!   [`LEASE_NS`] (30 s) after the last time that user was seen at the
//!   screen, if no look at all succeeds meanwhile. Any look (a request's
//!   too) that sees another uid ends the lease at once, until a look
//!   confirms that user or the memory is rotated; during a run of unknown
//!   answers it ends no later than [`UNKNOWN_FOR_A_CHANGE_NS`] after the
//!   run began. Each look publishes the lease, so the audio path closes
//!   without waiting for the next wake.

/// How long, by the clock, configd's answers must stay unknown before
/// they count as a change: 1 s, well inside the lease. A short blip of
/// unknown answers (several wakes in a row, now that every wake looks) is
/// not a change; it is a sign that the user left, so it closes long before
/// the lease would.
pub const UNKNOWN_FOR_A_CHANGE_NS: u64 = 1_000_000_000;

/// How long the audio path serves the user the name went to after the
/// last look that confirmed that user, when there is no news at all: 30 s.
/// A fail-closed backstop for a ticker that never looks again, never no
/// limit (a dead ticker would leave a departed user connected for good).
/// It is long because the user at the screen must not go silent: the
/// ticker has been seen waking 12.3 s late on macOS 27.3 (cardtest.3),
/// and 4274 ms before that (Stream #159). Signs that the user left do not
/// wait for it: a look that answers another uid closes at once, and
/// unknown answers once they have lasted [`UNKNOWN_FOR_A_CHANGE_NS`].
pub const LEASE_NS: u64 = 30_000_000_000;

const _: () = assert!(UNKNOWN_FOR_A_CHANGE_NS < LEASE_NS);

/// Tells a change of the console user from a lookup that failed for a moment.
#[derive(Debug, Default, Clone)]
pub struct ConsoleWatch {
    /// When the current run of unknown answers began.
    unknown_since: Option<u64>,
}

impl ConsoleWatch {
    pub const fn new() -> ConsoleWatch {
        ConsoleWatch {
            unknown_since: None,
        }
    }

    /// One look at the console at `now` (`console`) while the name was
    /// given to `granted`: true when the memory must be rotated. Another
    /// uid (the login window's 0 too) is a change at once; unknown answers
    /// only once they have lasted [`UNKNOWN_FOR_A_CHANGE_NS`] (from the
    /// first of the run to this one), with no known answer between.
    pub fn observe(&mut self, now: u64, granted: Option<u32>, console: Option<u32>) -> bool {
        let Some(granted) = granted else {
            self.unknown_since = None;
            return false;
        };
        match console {
            Some(uid) => {
                self.unknown_since = None;
                uid != granted
            }
            None => {
                let since = *self.unknown_since.get_or_insert(now);
                if now.saturating_sub(since) >= UNKNOWN_FOR_A_CHANGE_NS {
                    self.unknown_since = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// True during a run of unknown answers.
    pub fn pending(&self) -> bool {
        self.unknown_since.is_some()
    }

    /// When the current run of unknown answers began (None: no run).
    pub fn unknown_since(&self) -> Option<u64> {
        self.unknown_since
    }

    /// An unknown answer at `now` that must not rotate (a request's): it
    /// starts a run, or carries one on, and never ends it.
    fn note_unknown(&mut self, now: u64) {
        self.unknown_since.get_or_insert(now);
    }
}

/// What one call of the guard did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    /// The guard looked at the console.
    pub looked: bool,
    /// What the look answered (None: not known, or no look).
    pub console: Option<u32>,
    /// The look's answer differs from the one before it.
    pub changed: bool,
    /// The memory must be rotated now; the caller rotates, then calls
    /// `ConsoleGuard::revoke`.
    pub rotate: bool,
}

/// The rule for the console (see the module notes).
#[derive(Debug, Clone)]
pub struct ConsoleGuard {
    /// The uid the memory's name was last given to, since it was made.
    granted: Option<u32>,
    /// Tells a console change from a lookup that failed once.
    watch: ConsoleWatch,
    /// When a look last confirmed `granted` (or it was granted).
    confirmed: u64,
    /// The lease's lapse since the last confirmation was told (`lapsed`).
    lapse_told: bool,
    /// A look saw another uid at the screen: the lease is over until a look
    /// confirms `granted` again or the memory is rotated.
    departed: bool,
    /// The answer of the latest look (None before the first).
    seen: Option<Option<u32>>,
}

impl Default for ConsoleGuard {
    fn default() -> ConsoleGuard {
        ConsoleGuard::new()
    }
}

impl ConsoleGuard {
    pub const fn new() -> ConsoleGuard {
        ConsoleGuard {
            granted: None,
            watch: ConsoleWatch::new(),
            confirmed: 0,
            lapse_told: false,
            departed: false,
            seen: None,
        }
    }

    /// The uid the memory's name went to, if it went to anyone.
    pub fn granted(&self) -> Option<u32> {
        self.granted
    }

    /// The name was given to `uid` at `now`: a confirmation too.
    pub fn grant(&mut self, uid: u32, now: u64) {
        self.granted = Some(uid);
        self.confirm(now);
    }

    /// The memory was rotated: nobody holds the new name.
    pub fn revoke(&mut self) {
        self.granted = None;
        self.departed = false;
    }

    fn confirm(&mut self, now: u64) {
        self.confirmed = now;
        self.lapse_told = false;
        self.departed = false;
    }

    /// Any look's answer `console`: another uid than the one the name went
    /// to ends the lease at once.
    fn mark_departure(&mut self, console: Option<u32>) {
        if let (Some(g), Some(c)) = (self.granted, console) {
            if c != g {
                self.departed = true;
            }
        }
    }

    /// A look at the console made elsewhere (a request): whether the
    /// answer differs from the look before it. Not a confirmation.
    pub fn saw(&mut self, console: Option<u32>) -> bool {
        let changed = self.seen.is_some_and(|s| s != console);
        self.seen = Some(console);
        changed
    }

    /// A request's look (a `pdAc` request) that answered `console` at
    /// `now`: never rotates (the ticker or configd's notification does),
    /// but a successful look that finds the user the name went to renews
    /// the lease, like any other. `changed` as for `look`.
    pub fn request(&mut self, now: u64, console: Option<u32>) -> Look {
        let changed = self.saw(console);
        self.mark_departure(console);
        if console.is_some() && console == self.granted {
            // A known answer: it ends any run of unknown answers too.
            let _ = self.watch.observe(now, self.granted, console);
            self.confirm(now);
        } else if console.is_none() && self.granted.is_some() {
            // It bounds the lease as any unknown answer does; never rotates.
            self.watch.note_unknown(now);
        }
        Look {
            looked: true,
            console,
            changed,
            rotate: false,
        }
    }

    /// One look that answered `console` at `now`, whatever the rule:
    /// whether to rotate. An answer of the user the name went to confirms
    /// that user.
    pub fn look(&mut self, now: u64, console: Option<u32>) -> Look {
        let changed = self.saw(console);
        self.mark_departure(console);
        let rotate = self.watch.observe(now, self.granted, console);
        if !rotate && console.is_some() && console == self.granted {
            self.confirm(now);
        }
        Look {
            looked: true,
            console,
            changed,
            rotate,
        }
    }

    /// configd's notification at `now`: looks at once (`console`), the
    /// name out or not, and rotates by itself if it must; no wake needed.
    pub fn notified(&mut self, now: u64, console: impl FnOnce() -> Option<u32>) -> Look {
        self.look(now, console())
    }

    /// A ticker wake at `now`: while the name is out, looks (`console`).
    pub fn wake(&mut self, now: u64, console: impl FnOnce() -> Option<u32>) -> Look {
        if self.granted.is_none() {
            let _ = self.watch.observe(now, None, None);
            return Look::default();
        }
        self.look(now, console())
    }

    /// Whether the audio path may move audio to and from the memory at
    /// `now`: always with the name given to nobody, else only within the
    /// lease of the last confirmation.
    pub fn may_pass(&self, now: u64) -> bool {
        self.lease_until().is_none_or(|until| now < until)
    }

    /// The time from which the audio path is held (None: not held): 0 (at
    /// once) after a look saw another uid; else `LEASE_NS` after the last
    /// confirmation, and no later than `UNKNOWN_FOR_A_CHANGE_NS` after the
    /// first of a run of unknown answers.
    pub fn lease_until(&self) -> Option<u64> {
        self.granted?;
        if self.departed {
            return Some(0);
        }
        let until = self.confirmed.saturating_add(LEASE_NS);
        Some(match self.watch.unknown_since() {
            Some(since) => until.min(since.saturating_add(UNKNOWN_FOR_A_CHANGE_NS)),
            None => until,
        })
    }

    /// Once per lapse of the lease: how long ago, at `now`, the user the
    /// name went to was last confirmed. None while the lease holds, with
    /// nothing granted, or when this lapse was told already.
    pub fn lapsed(&mut self, now: u64) -> Option<u64> {
        if self.lapse_told || self.may_pass(now) {
            return None;
        }
        self.lapse_told = true;
        Some(now.saturating_sub(self.confirmed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_answers_are_a_change_only_once_they_last_1_s() {
        const S: u64 = 1_000_000_000;
        let mut w = ConsoleWatch::default();
        // Nobody given the name: nothing to rotate.
        assert!(!w.observe(0, None, Some(502)));
        assert!(!w.observe(0, None, None));
        // The same user: no change.
        assert!(!w.observe(S, Some(501), Some(501)));
        // Another user: at once.
        assert!(w.observe(S, Some(501), Some(502)));
        // The login window (uid 0) is another user too.
        assert!(w.observe(S, Some(501), Some(0)));
        // Unknown, unknown again soon after, then known: no change.
        assert!(!w.observe(2 * S, Some(501), None));
        assert!(!w.observe(2 * S + S / 10, Some(501), None));
        assert!(!w.observe(2 * S + S / 5, Some(501), Some(501)));
        // A new run counts from its own start.
        assert!(!w.observe(3 * S, Some(501), None));
        assert!(!w.observe(4 * S - 1, Some(501), None));
        assert!(w.observe(4 * S, Some(501), None));
    }

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;
    /// The ticker's usual wake: a quarter of a zero period.
    const WAKE: u64 = 85_333_333;
    /// The audio path's lease, as the PM set it (round 4).
    const LEASE: u64 = 30 * S;
    const _: () = assert!(LEASE == LEASE_NS);

    /// A guard as the plug-in has it in Core Audio's helper (configd's
    /// notification set up or not makes no difference to the rule now).
    fn guard() -> ConsoleGuard {
        ConsoleGuard::new()
    }

    /// Ticker wakes at `times`, the console answering `console(t)`; a
    /// rotation revokes, as the plug-in does. The time of the first rotation.
    fn wakes(
        g: &mut ConsoleGuard,
        times: impl IntoIterator<Item = u64>,
        console: impl Fn(u64) -> Option<u32>,
    ) -> Option<u64> {
        let mut first = None;
        for t in times {
            if g.wake(t, || console(t)).rotate {
                g.revoke();
                first.get_or_insert(t);
            }
        }
        first
    }

    #[test]
    fn a_console_change_with_wakes_5_s_apart_is_cut_off_by_the_lease() {
        // The owner's run: the second user (503) logs out (the plug-in
        // rotates at once), logs back in and is granted, then switches away:
        // the login window (0) has the screen at T. No notification; the
        // throttled ticker wakes 5 s apart.
        let mut g = guard();
        let t0 = 100 * S;
        g.grant(503, t0);
        g.revoke();
        let login = t0 + 10 * S;
        g.grant(503, login);
        let at = login + S;
        let console = |t: u64| Some(if t < at { 503 } else { 0 });
        let ticks = (1..)
            .map(|k| login + 5 * S * k)
            .take_while(|&t| t <= at + LEASE);
        let rotated = wakes(&mut g, ticks, console);
        assert!(
            rotated.is_some_and(|r| r <= at + LEASE) || !g.may_pass(at + LEASE),
            "neither rotated nor stopped by T + lease"
        );
    }

    #[test]
    fn with_85_ms_wakes_and_no_notification_the_rotation_is_within_2_wakes() {
        let mut g = guard();
        let t0 = 50 * S;
        g.grant(501, t0);
        // Half way between wakes 117 and 118 after the grant.
        let at = t0 + 117 * WAKE + WAKE / 2;
        let console = |t: u64| Some(if t < at { 501 } else { 502 });
        let rotated = wakes(&mut g, (1..=200).map(|k| t0 + k * WAKE), console);
        let second_wake_after = t0 + 119 * WAKE;
        assert!(
            rotated.is_some_and(|r| r > at && r <= second_wake_after),
            "rotated at {rotated:?}, the change at {at}, the second wake after it at {second_wake_after}"
        );
    }

    #[test]
    fn a_notification_with_no_wake_rotates_by_itself() {
        let mut g = guard();
        g.grant(501, 10 * S);
        let look = g.notified(11 * S, || Some(502));
        assert!(look.looked, "the notification did not look");
        assert!(look.rotate, "the notification did not rotate");
    }

    #[test]
    fn a_grant_after_a_revoke_is_cut_off_within_2_s_with_io_stopped() {
        // Logout (rotated), login (granted again, nothing granted between),
        // then a fast switch away. IO stopped: the lease protects nothing,
        // so the look itself must rotate within 2 s. The ticker's timer
        // slips to a wake every 500 ms; no notification arrives.
        let mut g = guard();
        let t0 = 20 * S;
        g.grant(503, t0);
        // Wakes while the first grant was out.
        let first = wakes(&mut g, (1..=7).map(|k| t0 + k * 500 * MS), |_| Some(503));
        assert_eq!(first, None);
        g.revoke();
        let login = t0 + 30 * S;
        g.grant(503, login);
        let at = login + 3 * S + 250 * MS;
        let console = |t: u64| Some(if t < at { 503 } else { 0 });
        let ticks = (1..=60).map(|k| login + k * 500 * MS);
        let rotated = wakes(&mut g, ticks, console);
        assert!(
            rotated.is_some_and(|r| r <= at + 2 * S),
            "rotated at {rotated:?}, the change at {at}"
        );
    }

    #[test]
    fn the_lease_stays_fresh_for_the_rightful_user() {
        let mut g = guard();
        let t0 = 5 * S;
        g.grant(501, t0);
        // Usual wakes for a minute: audio always passes.
        let mut t = t0;
        for _ in 0..(60 * S / WAKE) {
            assert!(g.may_pass(t + WAKE - 1), "a dropout at {t}");
            t += WAKE;
            assert!(!g.wake(t, || Some(501)).rotate);
        }
        // Wakes that slip up to 1.9 s apart still keep it fresh.
        for _ in 0..30 {
            assert!(g.may_pass(t + 1_900 * MS - 1), "a dropout at {t}");
            t += 1_900 * MS;
            assert!(!g.wake(t, || Some(501)).rotate);
        }
        // One unknown answer between confirmations is no dropout either.
        t += WAKE;
        assert!(!g.wake(t, || None).rotate);
        assert!(g.may_pass(t + WAKE));
        t += WAKE;
        assert!(!g.wake(t, || Some(501)).rotate);
        assert!(g.may_pass(t + LEASE - 1));
    }

    #[test]
    fn with_nothing_granted_the_audio_path_is_not_held() {
        let mut g = guard();
        assert!(g.may_pass(0));
        g.grant(501, S);
        g.revoke();
        assert!(g.may_pass(100 * S));
    }
    #[test]
    fn a_lapse_is_told_once_until_confirmed_again() {
        let mut g = guard();
        g.grant(501, S);
        assert_eq!(g.lapsed(S + LEASE - 1), None);
        assert_eq!(g.lapsed(S + LEASE + 5 * MS), Some(LEASE + 5 * MS));
        assert_eq!(g.lapsed(S + LEASE + 10 * MS), None);
        assert!(!g.may_pass(S + LEASE + 10 * MS));
        // Confirmed: passes, and the next lapse is told again.
        assert!(!g.wake(10 * S, || Some(501)).rotate);
        assert!(g.may_pass(10 * S));
        assert_eq!(g.lapsed(10 * S + LEASE), Some(LEASE));
        // With nothing granted there is no lapse.
        g.revoke();
        assert_eq!(g.lapsed(100 * S), None);
    }

    #[test]
    fn an_unknown_answer_or_another_user_does_not_confirm() {
        let mut g = guard();
        g.grant(501, S);
        assert!(!g.wake(2 * S, || None).rotate);
        assert!(!g.may_pass(S + LEASE));
        let look = g.wake(2 * S + WAKE, || Some(502));
        assert!(look.rotate && look.changed && look.console == Some(502));
    }

    #[test]
    fn a_look_says_when_the_answer_changed() {
        let mut g = guard();
        g.grant(501, S);
        assert!(!g.wake(2 * S, || Some(501)).changed);
        assert!(!g.wake(3 * S, || Some(501)).changed);
        assert!(g.saw(Some(0)));
        assert!(!g.saw(Some(0)));
        let n = g.notified(4 * S, || Some(0));
        assert!(n.looked && !n.changed && n.rotate);
    }

    #[test]
    fn a_requests_look_renews_the_lease_but_never_rotates() {
        let mut g = guard();
        g.grant(501, S);
        assert!(!g.may_pass(S + LEASE));
        let l = g.request(S + LEASE, Some(501));
        assert!(l.looked && !l.rotate);
        assert!(g.may_pass(S + LEASE + LEASE - 1));
        // Unknown or another user: no renewal, and no rotation either.
        let past = S + 2 * LEASE + S;
        assert!(!g.request(past, None).rotate);
        assert!(!g.may_pass(past));
        let l = g.request(past, Some(502));
        assert!(!l.rotate && l.changed);
        assert!(!g.may_pass(past));
        assert_eq!(g.granted(), Some(501));
    }

    #[test]
    fn a_short_blip_of_unknown_answers_does_not_rotate() {
        // configd unknown for 0.5 s (six wakes in a row), then the same user.
        let mut g = guard();
        let t0 = 7 * S;
        g.grant(501, t0);
        let from = t0 + 10 * S;
        let console = |t: u64| {
            if (from..from + 500 * MS).contains(&t) {
                None
            } else {
                Some(501)
            }
        };
        let ticks: Vec<u64> = (1..=300).map(|k| t0 + k * WAKE).collect();
        let mut held = false;
        for &t in &ticks {
            assert!(!g.wake(t, || console(t)).rotate, "rotated at {t}");
            held |= !g.may_pass(t);
        }
        assert!(!held, "the rightful user was held");
        assert_eq!(g.granted(), Some(501));
    }

    #[test]
    fn a_long_spell_of_unknown_answers_rotates_within_the_lease() {
        let mut g = guard();
        let t0 = 7 * S;
        g.grant(501, t0);
        let from = t0 + 5 * S + 10 * MS;
        let console = |t: u64| (t < from).then_some(501);
        let rotated = wakes(&mut g, (1..=200).map(|k| t0 + k * WAKE), console);
        // The first unknown answer comes at the first wake after `from`;
        // a rotation one second of unknown answers later, inside the lease.
        assert!(
            rotated.is_some_and(|r| r >= from + UNKNOWN_FOR_A_CHANGE_NS
                && r <= from + UNKNOWN_FOR_A_CHANGE_NS + 2 * WAKE
                && r < from + LEASE),
            "rotated at {rotated:?}, unknown from {from}"
        );
    }

    #[test]
    fn a_requests_look_that_finds_the_user_ends_a_run_of_unknown_answers() {
        let mut g = guard();
        g.grant(501, S);
        assert!(!g.wake(2 * S, || None).rotate);
        // A request finds the rightful user meanwhile.
        assert!(!g.request(2 * S + 500 * MS, Some(501)).rotate);
        // 1.2 s after the first unknown answer: not a run of 1 s any more.
        assert!(!g.wake(3 * S + 200 * MS, || None).rotate);
        assert_eq!(g.granted(), Some(501));
    }

    #[test]
    fn a_request_that_sees_another_uid_closes_at_once() {
        let mut g = guard();
        g.grant(501, S);
        let l = g.request(2 * S, Some(502));
        assert!(!l.rotate);
        assert!(!g.may_pass(2 * S), "another uid left the lease open");
        assert!(g.lease_until().is_some_and(|u| u <= 2 * S));
        // Until a look confirms the user again.
        let _ = g.request(3 * S, Some(501));
        assert!(g.may_pass(3 * S));
        // Or the memory is rotated: nothing granted, nothing held.
        let _ = g.request(4 * S, Some(502));
        g.revoke();
        assert_eq!(g.lease_until(), None);
    }

    #[test]
    fn unknown_answers_bound_the_lease_to_1_s() {
        let mut g = guard();
        g.grant(501, S);
        let l = g.look(2 * S, None);
        assert!(!l.rotate);
        assert_eq!(g.lease_until(), Some(2 * S + UNKNOWN_FOR_A_CHANGE_NS));
        assert!(g.may_pass(3 * S - 1));
        assert!(!g.may_pass(3 * S));
        // A known answer ends the run, and the full lease is back.
        let _ = g.look(2 * S + S / 2, Some(501));
        assert_eq!(g.lease_until(), Some(2 * S + S / 2 + LEASE));
        // A request's unknown answer starts a run as well.
        let _ = g.request(10 * S, None);
        assert_eq!(g.lease_until(), Some(10 * S + UNKNOWN_FOR_A_CHANGE_NS));
    }
}
