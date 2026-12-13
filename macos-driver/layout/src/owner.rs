//! Which program owns the card.
//!
//! The owner is a process id in the header (0 when none). A claim is a
//! compare-and-swap on it, so two claimants cannot both win. A claim over
//! someone else's id succeeds only when that process is gone or its
//! heartbeat (stamped by `publish_target`, and by a fresh claim) is older
//! than [`OWNER_SILENT_SECS`].
//!
//! Not for the real-time thread: `claim` calls the caller's `alive`.

use std::sync::atomic::Ordering;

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
    /// heartbeat is more than [`OWNER_SILENT_SECS`] older than `now_ticks`.
    /// A fresh claim stamps the heartbeat with `now_ticks` and publishes no
    /// clock target.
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
                now_ticks.saturating_sub(self.heartbeat()) as f64
                    > OWNER_SILENT_SECS * ticks_per_second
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
                return Ok(());
            }
        }
    }

    /// Gives the card up, if `pid` holds it. Anyone else's call is ignored.
    pub fn release(&self, pid: u32) {
        let _ = self.header().owner.compare_exchange(
            u64::from(pid),
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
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
