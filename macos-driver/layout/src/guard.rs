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
}
