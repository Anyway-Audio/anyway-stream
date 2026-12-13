// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Which program owns the card.
//!
//! The owner is a process id in the header (0 when none). A claim is a
//! compare-and-swap on it, so two claimants cannot both win. A claim over
//! someone else's id succeeds only when that process is gone or its
//! heartbeat (stamped by `publish_target`, and by a fresh claim) is older
//! than [`OWNER_SILENT_SECS`] or stamped in the future (more than
//! [`HEARTBEAT_AHEAD_SECS`](crate::HEARTBEAT_AHEAD_SECS) ahead).
//!
//! Not for the real-time thread: `claim` calls the caller's `alive`.

use std::sync::atomic::Ordering;

use crate::clock::heartbeat_fresh;
use crate::region::Region;

/// An owner whose heartbeat is older than this many seconds may be replaced.
pub const OWNER_SILENT_SECS: f64 = 2.0;

/// The card already has a live owner, whose process id this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy {
    pub pid: u32,
}

impl Region {
    /// Tries to make `pid` (not 0) the owner. Succeeds if there is no owner,
    /// the owner is `pid` already, `alive(owner)` is false, or the owner's
    /// heartbeat is more than [`OWNER_SILENT_SECS`] older than `now_ticks`
    /// or more than a millisecond ahead of it.
    /// A fresh claim stamps the heartbeat with `now_ticks`; one that replaces
    /// another owner also unsets that owner's clock target. It publishes none.
    pub fn claim(
        &self,
        pid: u32,
        now_ticks: u64,
        ticks_per_second: f64,
        alive: impl Fn(u32) -> bool,
    ) -> Result<(), Busy> {
        assert!(pid != 0, "0 means no owner");
        let owner = &self.header().owner;
        loop {
            let cur = owner.load(Ordering::Acquire);
            let silent = || {
                !heartbeat_fresh(
                    self.heartbeat(),
                    now_ticks,
                    ticks_per_second,
                    OWNER_SILENT_SECS,
                )
            };
            let free = cur == 0 || cur == u64::from(pid) || !alive(cur as u32) || silent();
            if !free {
                return Err(Busy { pid: cur as u32 });
            }
            // Stamp before swapping, so a rival that sees us as owner never
            // sees the previous owner's old heartbeat and takes the card.
            // Every claimant that gets here is eligible, and a loser's stamp
            // is as fresh as the winner's.
            self.set_heartbeat(now_ticks);
            if owner
                .compare_exchange(cur, u64::from(pid), Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                if cur != u64::from(pid) {
                    // The previous owner's last line must not come back to life.
                    self.clear_target();
                }
                return Ok(());
            }
        }
    }

    /// Gives the card up, if `pid` holds it, and withdraws its clock target.
    /// Anyone else's call is ignored.
    pub fn release(&self, pid: u32) {
        let held = self.header().owner.compare_exchange(
            u64::from(pid),
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        if held.is_ok() {
            self.clear_target();
        }
    }

    /// The owning process id, if any.
    pub fn owner(&self) -> Option<u32> {
        match self.header().owner.load(Ordering::Acquire) {
            0 => None,
            p => Some(p as u32),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::test_support::Buf;
    use crate::ClockTarget;
    use std::sync::atomic::AtomicU32;

    const TPS: f64 = 24_000_000.0;
    const T0: u64 = 5_000_000_000;

    fn secs(s: f64) -> u64 {
        (s * TPS) as u64
    }

    fn region() -> (Buf, Region) {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 1) };
        (b, r)
    }

    fn live(_: u32) -> bool {
        true
    }

    #[test]
    fn free_card_is_claimed() {
        let (_b, r) = region();
        assert_eq!(r.owner(), None);
        assert_eq!(r.claim(100, T0, TPS, live), Ok(()));
        assert_eq!(r.owner(), Some(100));
    }

    #[test]
    fn second_claim_is_busy() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        assert_eq!(r.claim(200, T0 + 1, TPS, live), Err(Busy { pid: 100 }));
        assert_eq!(r.owner(), Some(100));
    }

    #[test]
    fn same_pid_reclaims() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        assert_eq!(r.claim(100, T0 + 1, TPS, live), Ok(()));
        assert_eq!(r.owner(), Some(100));
    }

    #[test]
    fn release_frees() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        r.release(100);
        assert_eq!(r.owner(), None);
        assert_eq!(r.claim(200, T0, TPS, live), Ok(()));
    }

    #[test]
    fn release_by_other_pid_is_ignored() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        r.release(200);
        assert_eq!(r.owner(), Some(100));
    }

    #[test]
    fn dead_owner_is_replaced() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        assert_eq!(r.claim(200, T0 + 1, TPS, |pid| pid != 100), Ok(()));
        assert_eq!(r.owner(), Some(200));
    }

    #[test]
    fn silent_owner_is_replaced_after_two_seconds() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        assert_eq!(
            r.claim(200, T0 + secs(1.9), TPS, live),
            Err(Busy { pid: 100 })
        );
        assert_eq!(r.claim(200, T0 + secs(2.1), TPS, live), Ok(()));
        assert_eq!(r.owner(), Some(200));
    }

    #[test]
    fn owner_with_a_heartbeat_from_the_future_is_replaced() {
        let (_b, r) = region();
        // The owner stamped its claim 100 s ahead of the claimant's clock.
        r.claim(100, T0 + secs(100.0), TPS, live).unwrap();
        assert_eq!(r.claim(200, T0, TPS, live), Ok(()));
        assert_eq!(r.owner(), Some(200));
    }

    #[test]
    fn owner_a_moment_ahead_is_not_replaced() {
        let (_b, r) = region();
        // Two clocks read in close order: up to a millisecond ahead is live.
        r.claim(100, T0 + secs(0.000_9), TPS, live).unwrap();
        assert_eq!(r.claim(200, T0, TPS, live), Err(Busy { pid: 100 }));
        assert_eq!(r.owner(), Some(100));
    }

    #[test]
    fn publishing_keeps_the_owner_from_going_silent() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        let t = ClockTarget {
            host_ticks: T0,
            frame: 0.0,
            ratio: 1.0,
        };
        r.publish_target(t, T0 + secs(1.5));
        assert_eq!(
            r.claim(200, T0 + secs(3.0), TPS, live),
            Err(Busy { pid: 100 })
        );
    }

    #[test]
    fn a_new_claim_publishes_no_target() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        assert_eq!(r.target(T0, TPS), None);
    }

    fn publish(r: &Region, at: u64) -> ClockTarget {
        let t = ClockTarget {
            host_ticks: at,
            frame: 0.0,
            ratio: 1.0,
        };
        r.publish_target(t, at);
        t
    }

    #[test]
    fn replacing_claim_does_not_revive_the_old_target() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        let t = publish(&r, T0);
        assert_eq!(r.target(T0 + 1, TPS), Some(t));
        // 100 goes silent; 200 takes over at +2.1 s.
        let now = T0 + secs(2.1);
        r.claim(200, now, TPS, live).unwrap();
        assert_eq!(r.target(now, TPS), None);
        // The new owner's own publish works.
        let t2 = publish(&r, now + 1);
        assert_eq!(r.target(now + 2, TPS), Some(t2));
    }

    #[test]
    fn same_pid_reclaim_keeps_its_target() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        let t = publish(&r, T0);
        r.claim(100, T0 + 1, TPS, live).unwrap();
        assert_eq!(r.target(T0 + 2, TPS), Some(t));
    }

    #[test]
    fn release_withdraws_the_target() {
        let (_b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        publish(&r, T0);
        r.release(200);
        assert!(r.target(T0 + 1, TPS).is_some());
        r.release(100);
        assert_eq!(r.target(T0 + 1, TPS), None);
        // A claim right after the release does not revive it either.
        r.claim(300, T0 + 2, TPS, live).unwrap();
        assert_eq!(r.target(T0 + 3, TPS), None);
    }

    #[test]
    fn init_clears_the_owner_and_reconfigure_keeps_it() {
        let (b, r) = region();
        r.claim(100, T0, TPS, live).unwrap();
        r.reconfigure(8, 8);
        assert_eq!(r.owner(), Some(100));
        let r = unsafe { Region::init(b.0, 2, 2, 2) };
        assert_eq!(r.owner(), None);
    }

    #[test]
    fn racing_claims_one_winner() {
        let (_b, r) = region();
        let wins = AtomicU32::new(0);
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for pid in 1..=8u32 {
                let (wins, start) = (&wins, &start);
                s.spawn(move || {
                    start.wait();
                    if r.claim(pid, T0, TPS, live).is_ok() {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(wins.load(Ordering::Relaxed), 1);
        assert!(r.owner().is_some());
    }

    #[test]
    fn racing_claims_on_a_silent_owner_one_winner() {
        let (_b, r) = region();
        r.claim(999, T0, TPS, live).unwrap();
        let wins = AtomicU32::new(0);
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for pid in 1..=8u32 {
                let (wins, start) = (&wins, &start);
                s.spawn(move || {
                    start.wait();
                    if r.claim(pid, T0 + secs(5.0), TPS, live).is_ok() {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(wins.load(Ordering::Relaxed), 1);
    }
}
