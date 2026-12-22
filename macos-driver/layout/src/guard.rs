// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When the plug-in looks at who is at the Mac's screen, and when it cuts
//! off the user its memory's name went to: the rule alone, with no clock
//! and no system call of its own, so it is tested with a fake clock (and on
//! Linux too).
//!
//! The plug-in keeps one `ConsoleGuard` behind its access lock. A grant
//! (the name given to a uid), configd's notification and each ticker wake
//! go through it; it answers whether to rotate the memory. A look at the
//! console is a closure the guard calls only when its rule says to look.
//! Times are nanoseconds of one monotonic clock, from any origin.

/// Unknown answers in a row that count as a change.
const NONES_FOR_A_CHANGE: u8 = 2;

/// With configd's notification, the ticker also looks at the console once
/// in this many wakes, in case a notification is missed.
pub const POLL_EVERY: u32 = 24;

/// Tells a change of the console user from a lookup that failed once.
#[derive(Debug, Default, Clone)]
pub struct ConsoleWatch {
    /// Unknown answers in a row.
    nones: u8,
}

impl ConsoleWatch {
    pub const fn new() -> ConsoleWatch {
        ConsoleWatch { nones: 0 }
    }

    /// One look at the console (`console`) while the name was given to
    /// `granted`: true when the memory must be rotated. Another uid (the
    /// login window's 0 too) is a change at once; an unknown answer only
    /// when it is the second in a row.
    pub fn observe(&mut self, granted: Option<u32>, console: Option<u32>) -> bool {
        let Some(granted) = granted else {
            self.nones = 0;
            return false;
        };
        match console {
            Some(uid) => {
                self.nones = 0;
                uid != granted
            }
            None => {
                self.nones = self.nones.saturating_add(1);
                if self.nones >= NONES_FOR_A_CHANGE {
                    self.nones = 0;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// True after an unknown answer: the next wake looks again.
    pub fn pending(&self) -> bool {
        self.nones > 0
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
    /// configd said, or a request saw, that the console changed.
    told: bool,
    /// configd's notification is set up.
    notifying: bool,
    /// Wakes while a grant is out, for the occasional look.
    wakes: u32,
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
            told: false,
            notifying: false,
            wakes: 0,
            seen: None,
        }
    }

    /// Whether configd tells the plug-in when the console user changes.
    pub fn set_notifying(&mut self, on: bool) {
        self.notifying = on;
    }

    /// The uid the memory's name went to, if it went to anyone.
    pub fn granted(&self) -> Option<u32> {
        self.granted
    }

    /// The name was given to `uid` at `now`.
    pub fn grant(&mut self, uid: u32, _now: u64) {
        self.granted = Some(uid);
    }

    /// The memory was rotated: nobody holds the new name.
    pub fn revoke(&mut self) {
        self.granted = None;
    }

    /// A look at the console made elsewhere (a request): whether the
    /// answer differs from the look before it.
    pub fn saw(&mut self, console: Option<u32>) -> bool {
        let changed = self.seen.is_some_and(|s| s != console);
        self.seen = Some(console);
        changed
    }

    /// One look that answered `console`, made now whatever the rule:
    /// whether to rotate.
    pub fn look(&mut self, _now: u64, console: Option<u32>) -> Look {
        let changed = self.saw(console);
        let rotate = self.watch.observe(self.granted, console);
        Look {
            looked: true,
            console,
            changed,
            rotate,
        }
    }

    /// configd's notification (or a request that saw the console change)
    /// at `now`; `console` looks.
    pub fn notified(&mut self, _now: u64, _console: impl FnOnce() -> Option<u32>) -> Look {
        self.told = true;
        Look::default()
    }

    /// A ticker wake at `now`; `console` looks, if the rule says to.
    pub fn wake(&mut self, now: u64, console: impl FnOnce() -> Option<u32>) -> Look {
        let told = std::mem::take(&mut self.told);
        let Some(_) = self.granted else {
            let _ = self.watch.observe(None, None);
            return Look::default();
        };
        self.wakes = self.wakes.wrapping_add(1);
        let look = told
            || !self.notifying
            || self.watch.pending()
            || self.wakes.is_multiple_of(POLL_EVERY);
        if look {
            self.look(now, console())
        } else {
            Look::default()
        }
    }

    /// Whether the audio path may move audio to and from the memory at `now`.
    pub fn may_pass(&self, _now: u64) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_unknown_console_answer_is_not_a_change_and_two_are() {
        let mut w = ConsoleWatch::default();
        // Nobody given the name: nothing to rotate.
        assert!(!w.observe(None, Some(502)));
        assert!(!w.observe(None, None));
        // The same user: no change.
        assert!(!w.observe(Some(501), Some(501)));
        // Another user: at once.
        assert!(w.observe(Some(501), Some(502)));
        // The login window (uid 0) is another user too.
        assert!(w.observe(Some(501), Some(0)));
        // Unknown once, then known again: no change.
        assert!(!w.observe(Some(501), None));
        assert!(!w.observe(Some(501), Some(501)));
        // Unknown twice in a row: a change.
        assert!(!w.observe(Some(501), None));
        assert!(w.observe(Some(501), None));
    }

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;
    /// The ticker's usual wake: a quarter of a zero period.
    const WAKE: u64 = 85_333_333;
    /// The audio path's lease, as the brief sets it.
    const LEASE: u64 = 2 * S;

    /// A guard as the plug-in has it in Core Audio's helper: configd's
    /// notification set up (it just does not arrive in these tests).
    fn guard() -> ConsoleGuard {
        let mut g = ConsoleGuard::new();
        g.set_notifying(true);
        g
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
}
