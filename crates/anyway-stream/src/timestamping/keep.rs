// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A card's stamp setting is the whole card's, and stays when a program
//! ends. So what this program changes is remembered here, once for all its
//! clocks, and put back as it was when the last of them on that card ends:
//! unless somebody else changed the setting meanwhile, or a program that may
//! use the card's stamps started, which found the card set and would lose
//! them. A program that is killed puts nothing back.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use super::check::{put_back, PtpProgram};
use super::service::CardControl;
use super::CardSetting;

/// The programs that may use a card's stamps, each by a number of its own;
/// `None` where the system does not say.
pub(super) type Users = Option<BTreeSet<(u8, u64)>>;

/// The cards that clocks here use, by the number of the card's clock:
/// interfaces of one card (VLANs) have one setting and one clock.
#[derive(Default)]
pub(super) struct Cards {
    in_use: Mutex<Vec<Card>>,
    /// The filter that worked on a card where "all" gave no stamps, by the
    /// number of its clock: for as long as this program runs.
    worked: Mutex<Vec<(u32, u32)>>,
}

struct Card {
    phc_index: u32,
    clocks: usize,
    changed: Vec<Changed>,
}

/// A setting changed through one interface.
struct Changed {
    name: String,
    control: Arc<dyn CardControl>,
    before: CardSetting,
    /// As read back after the change.
    given: Option<CardSetting>,
    /// Who was there before the change.
    users: Users,
}

impl Cards {
    fn lock(&self) -> MutexGuard<'_, Vec<Card>> {
        self.in_use.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// This program's cards.
pub(super) static OURS: LazyLock<Arc<Cards>> = LazyLock::new(Arc::default);

/// One clock's hold on its card's setting: the setting is changed through
/// this alone, and put back when the last hold on the card is let go.
pub(crate) struct Keep {
    name: String,
    control: Arc<dyn CardControl>,
    phc_index: u32,
    /// `None`: whoever made this puts the setting back.
    cards: Option<Arc<Cards>>,
    left: AtomicBool,
    look: fn() -> Users,
}

impl Keep {
    /// Holds the card of interface `name`, whose clock is `phc_index`.
    pub(super) fn on(
        cards: Arc<Cards>,
        name: &str,
        phc_index: u32,
        control: Arc<dyn CardControl>,
        look: fn() -> Users,
    ) -> Keep {
        let mut all = cards.lock();
        match all.iter_mut().find(|card| card.phc_index == phc_index) {
            Some(card) => card.clocks += 1,
            None => all.push(Card {
                phc_index,
                clocks: 1,
                changed: Vec::new(),
            }),
        }
        drop(all);
        Keep {
            name: name.to_string(),
            control,
            phc_index,
            cards: Some(cards),
            left: AtomicBool::new(false),
            look,
        }
    }

    /// Sets the card and never puts it back: that is the caller's.
    pub(super) fn without_putting_back(control: Arc<dyn CardControl>) -> Keep {
        Keep {
            name: String::new(),
            control,
            phc_index: 0,
            cards: None,
            left: AtomicBool::new(false),
            look: || None,
        }
    }

    /// The setting now.
    pub(super) fn setting(&self) -> io::Result<CardSetting> {
        self.control.setting()
    }

    /// Whether `current` is what a clock of this program set.
    pub(super) fn is_ours(&self, current: CardSetting) -> bool {
        let Some(cards) = &self.cards else {
            return false;
        };
        let all = cards.lock();
        let mut changed = all
            .iter()
            .filter(|card| card.phc_index == self.phc_index)
            .flat_map(|card| &card.changed);
        changed.any(|changed| changed.given == Some(current))
    }

    /// The filter to begin with on this card, where "all" was tried and gave
    /// no stamps.
    pub(super) fn worked(&self) -> Option<u32> {
        let worked = self.cards.as_ref()?.worked.lock();
        let worked = worked.unwrap_or_else(|e| e.into_inner());
        let of_this = worked.iter().find(|(card, _)| *card == self.phc_index);
        of_this.map(|&(_, filter)| filter)
    }

    /// `filter` worked here where "all" gave no stamps.
    pub(super) fn remember(&self, filter: u32) {
        if let Some(cards) = &self.cards {
            let mut worked = cards.worked.lock().unwrap_or_else(|e| e.into_inner());
            worked.retain(|(card, _)| *card != self.phc_index);
            worked.push((self.phc_index, filter));
        }
    }

    /// Changes it from `current`; gives what the driver answered.
    pub(super) fn set(
        &self,
        current: CardSetting,
        setting: CardSetting,
    ) -> io::Result<CardSetting> {
        let Some(cards) = &self.cards else {
            return self.control.set(setting);
        };
        let mut all = cards.lock();
        // Put back already: the clock ends, and its threads a moment later.
        if self.left.load(Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::NotConnected));
        }
        // Before the change: who comes after it finds the card set.
        let users = (self.look)();
        let answer = self.control.set(setting)?;
        // Some drivers answer otherwise than they read back.
        let given = self.control.setting().ok();
        let Some(card) = all.iter_mut().find(|c| c.phc_index == self.phc_index) else {
            return Ok(answer);
        };
        match card.changed.iter_mut().find(|c| c.name == self.name) {
            // From what was set here: as it was before that.
            Some(changed) if changed.given == Some(current) => changed.given = given,
            other => {
                let changed = Changed {
                    name: self.name.clone(),
                    control: self.control.clone(),
                    before: current,
                    given,
                    users,
                };
                match other {
                    Some(old) => *old = changed,
                    None => card.changed.push(changed),
                }
            }
        }
        Ok(answer)
    }

    /// Lets go of the card; the last to do so puts its setting back.
    pub(super) fn leave(&self) {
        let Some(cards) = &self.cards else {
            return;
        };
        let mut all = cards.lock();
        if self.left.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(at) = all.iter().position(|c| c.phc_index == self.phc_index) else {
            return;
        };
        all[at].clocks -= 1;
        if all[at].clocks > 0 {
            return;
        }
        // From the last to the first: a VLAN's may lie on its card's.
        for changed in all.remove(at).changed.into_iter().rev() {
            let newcomer = match (&changed.users, (self.look)()) {
                (Some(before), Some(now)) => !now.is_subset(before),
                _ => true,
            };
            let program = match newcomer {
                true => PtpProgram::CardUnknown,
                false => PtpProgram::NoneSeen,
            };
            put_back(&*changed.control, changed.before, changed.given, program);
        }
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Who may use a card's stamps on this machine, but for this program: the
/// programs that keep PTP, chronyd (its `hwtimestamp`), and whoever has a
/// socket on PTP's event port, on any card.
#[cfg(target_os = "linux")]
pub(super) fn users() -> Users {
    use super::check::{listeners, processes, sockets_on_the_event_port};
    let net = |file: &str| std::fs::read_to_string(format!("/proc/thread-self/net/{file}"));
    let own: BTreeSet<u64> = std::fs::read_dir("/proc/self/fd")
        .ok()?
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|link| {
            let link = link.to_str()?;
            link.strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect();
    let unix = net("unix").unwrap_or_default();
    let listening = listeners(&unix);
    let udp = net("udp").ok()? + &net("udp6").unwrap_or_default();
    let sockets = sockets_on_the_event_port(&udp, &listening)
        .into_iter()
        .filter(|number| !own.contains(number))
        .map(|number| (0, number));
    Some(
        sockets
            .chain(processes().into_iter().map(|pid| (1, pid)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::service::tests::FakeControl;
    use super::super::{FILTER_ALL, FILTER_NONE, FILTER_PTP_V2_EVENT, TX_OFF, TX_ON};
    use super::*;

    const OFF: CardSetting = CardSetting {
        tx_type: TX_OFF,
        rx_filter: FILTER_NONE,
    };
    const EVENTS: CardSetting = CardSetting {
        tx_type: TX_ON,
        rx_filter: FILTER_PTP_V2_EVENT,
    };
    const ALL: CardSetting = CardSetting {
        tx_type: TX_ON,
        rx_filter: FILTER_ALL,
    };

    fn nobody() -> Users {
        Some(BTreeSet::new())
    }

    fn now(control: &FakeControl) -> CardSetting {
        control.setting.lock().unwrap().unwrap()
    }

    fn keep(cards: &Arc<Cards>, name: &str, control: &FakeControl, look: fn() -> Users) -> Keep {
        Keep::on(cards.clone(), name, 0, Arc::new(control.clone()), look)
    }

    #[test]
    fn the_last_clock_on_a_card_puts_its_setting_back() {
        let (cards, control) = (Arc::default(), FakeControl::off());
        let first = keep(&cards, "eth0", &control, nobody);
        first.set(OFF, ALL).unwrap();
        // A second clock, on a VLAN of the same card, finds it set.
        let second = keep(&cards, "eth0.10", &control, nobody);
        first.leave();
        assert_eq!(now(&control), ALL, "the second still uses it");
        // The first's threads, a moment longer alive, set nothing any more.
        assert!(first.set(OFF, ALL).is_err());
        drop(first);
        assert_eq!(now(&control), ALL);
        drop(second);
        assert_eq!(now(&control), OFF);
        assert!(cards.lock().is_empty());
    }

    #[test]
    fn a_setting_widened_twice_goes_back_to_what_it_was_first() {
        let (cards, control) = (Arc::default(), FakeControl::off());
        let hold = keep(&cards, "eth0", &control, nobody);
        hold.set(OFF, EVENTS).unwrap();
        hold.set(EVENTS, ALL).unwrap();
        drop(hold);
        assert_eq!(now(&control), OFF);
        // Another program's in between is what it goes back to then.
        let hold = keep(&cards, "eth0", &control, nobody);
        hold.set(OFF, ALL).unwrap();
        *control.setting.lock().unwrap() = Some(EVENTS);
        hold.set(EVENTS, ALL).unwrap();
        drop(hold);
        assert_eq!(now(&control), EVENTS);
    }

    /// Two interfaces of one card, each changed through: undone from the
    /// last to the first.
    #[test]
    fn changes_through_two_interfaces_are_undone_in_reverse() {
        let (cards, control) = (Arc::default(), FakeControl::off());
        let first = keep(&cards, "eth0", &control, nobody);
        let second = keep(&cards, "eth0.10", &control, nobody);
        first.set(OFF, EVENTS).unwrap();
        second.set(EVENTS, ALL).unwrap();
        drop(first);
        drop(second);
        assert_eq!(now(&control), OFF);
    }

    #[test]
    fn what_another_program_set_or_may_use_is_left() {
        let (cards, control) = (Arc::default(), FakeControl::off());
        let hold = keep(&cards, "eth0", &control, nobody);
        hold.set(OFF, ALL).unwrap();
        *control.setting.lock().unwrap() = Some(EVENTS);
        drop(hold);
        assert_eq!(now(&control), EVENTS);

        // One started after the card was set, and is there at the end.
        static LOOKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let one_more = || {
            Some(
                (0..=LOOKS.fetch_add(1, Ordering::SeqCst))
                    .map(|n| (1, n))
                    .collect(),
            )
        };
        let control = FakeControl::off();
        let hold = keep(&cards, "eth0", &control, one_more);
        hold.set(OFF, ALL).unwrap();
        drop(hold);
        assert_eq!(now(&control), ALL);

        // Who cannot be looked for may be there.
        let control = FakeControl::off();
        let hold = keep(&cards, "eth0", &control, || None);
        hold.set(OFF, ALL).unwrap();
        drop(hold);
        assert_eq!(now(&control), ALL);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_programs_own_sockets_are_no_users() {
        let users = users().expect("/proc says");
        let own = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let number = super::super::linux::socket_number(&own).unwrap();
        assert!(!users.contains(&(0, number)));
    }
}
