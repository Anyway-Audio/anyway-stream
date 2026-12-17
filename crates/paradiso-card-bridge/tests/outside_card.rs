// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A card written outside this crate, with its public items only (no
//! `test-support`): if this builds, another system's card can be written
//! against [`CardHost`].

use paradiso_card_bridge::line::{CardHealth, CardIo, Reattach, Reattached, Stale};
use paradiso_card_bridge::{
    Bridge, Browser, CardError, CardHost, ClockStatus, Lookup, OwnError, Owned, StreamInfo,
    Waiting, Why,
};

/// A card that answers what it is told to.
struct OutsideCard {
    channels: (usize, usize),
    /// What its calls give.
    answer: Result<(), CardError>,
}

struct OutsideIo {
    channels: (usize, usize),
    reattached: Reattached,
}

impl CardHost for OutsideCard {
    type Io = OutsideIo;

    fn own() -> Result<OutsideCard, OwnError> {
        Err(OwnError::Missing)
    }
    fn channels(&self) -> (usize, usize) {
        self.channels
    }
    fn most_channels(&self) -> usize {
        64
    }
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError> {
        self.channels = (inputs, outputs);
        self.answer.clone()
    }
    fn set_names(
        &mut self,
        _inputs: &[(u32, String)],
        _outputs: &[(u32, String)],
    ) -> Result<(), CardError> {
        self.answer.clone()
    }
    fn clear_names(&mut self) -> Result<(), CardError> {
        self.answer.clone()
    }
    fn io(&mut self) -> Result<OutsideIo, CardError> {
        Ok(OutsideIo {
            channels: self.channels,
            reattached: Reattached::Counts(self.channels.0, self.channels.1),
        })
    }
}

impl CardIo for OutsideIo {
    fn channels(&self) -> (usize, usize) {
        self.channels
    }
    fn input_lead(&self) -> u32 {
        144
    }
    fn output_lag(&self) -> u32 {
        48
    }
    fn frame_at(&self, _: i64) -> f64 {
        0.0
    }
    fn publish_line(&self, _: i64, _: f64, _: f64) {}
    fn write_input(&self, _: u64, _: &[f32]) -> Result<(), Stale> {
        Err(Stale)
    }
    fn read_output(&self, _: u64, out: &mut [f32]) -> Result<usize, Stale> {
        out.fill(0.0);
        Ok(0)
    }
    fn health(&self) -> CardHealth {
        CardHealth::new(3, true)
    }
}

impl Reattach for OutsideIo {
    fn reattach(&mut self) -> Reattached {
        self.reattached
    }
}

#[test]
fn the_root_carries_the_library_types_the_bridge_gives_and_the_browser_to_find_a_stream() {
    // What the bridge's own types carry, and what the crate's example
    // needs to find a stream by name, without depending on `paradiso`.
    fn _carried(_: Option<StreamInfo>, _: Option<ClockStatus>, _: Option<Why>) {}
    let _: fn(std::net::Ipv4Addr, &Lookup) -> _ = Browser::start;
    let _ = Lookup::Multicast;
    // A send's wait is matched, never compared with text.
    let words = |waiting: &Waiting| match waiting {
        Waiting::NoClock => "no clock".to_string(),
        Waiting::Withdrawal { of, .. } => format!("held for {of}"),
        Waiting::Failed(error) => error.clone(),
        _ => "newer".to_string(),
    };
    assert_eq!(words(&Waiting::NoClock), "no clock");
}

#[test]
fn a_card_outside_the_crate_can_give_every_answer_a_card_must() {
    let owned = [
        OwnError::Missing,
        OwnError::owned(None),
        OwnError::owned(Some(4242)),
        OwnError::Other("no sound server".into()),
    ];
    assert_eq!(owned[1].to_string(), "another program has the card");
    let _: &dyn std::error::Error = &owned[2];
    let refused = [
        CardError::refused("no such size"),
        CardError::timed_out(),
        CardError::owned(None),
        CardError::owned(Some(4242)),
        CardError::other("the server went away"),
    ];
    let _: &dyn std::error::Error = &refused[0];
    let answers = [
        Reattached::Counts(2, 2),
        Reattached::Busy(None),
        Reattached::Busy(Some(4242)),
        Reattached::Unavailable,
    ];
    let mut io = OutsideIo {
        channels: (2, 2),
        reattached: answers[3],
    };
    assert_eq!(io.reattach(), Reattached::Unavailable);
    assert_eq!(io.health(), CardHealth::new(3, true));
    assert_eq!(io.write_input(0, &[]), Err(Stale));

    // A host that made its card itself, and the bridge named on it.
    let card = OutsideCard {
        channels: (2, 2),
        answer: Err(refused[1].clone()),
    };
    let mut owned: Owned<OutsideCard> = Owned::new(card);
    assert_eq!(owned.channels(), (2, 2));
    assert!(owned.set_channels(4, 4).is_err());
    let _ = Bridge::<OutsideCard>::own;
    assert!(Bridge::<OutsideCard>::own().is_err());
}

#[test]
fn a_card_outside_says_how_it_is_driven_and_keeps_the_defaults_it_does_not_change() {
    // What a card that drives another system's graph says of itself.
    let health = CardHealth::new(3, false)
        .with_driven(false)
        .with_unfinished(2);
    assert_eq!(
        (
            health.input_missing,
            health.idle,
            health.driven,
            health.unfinished
        ),
        (3, false, false, 2)
    );
    // A card that says nothing of it is driven and finishes its cycles.
    let plain = CardHealth::new(3, true);
    assert!(plain.driven);
    assert_eq!(plain.unfinished, 0);
    assert_eq!(CardHealth::default(), CardHealth::new(0, false));
    // The defaults of the methods a card need not write.
    let io = OutsideIo {
        channels: (2, 2),
        reattached: Reattached::Unavailable,
    };
    assert_eq!(io.timing_epoch(), 0);
    let mut card = OutsideCard {
        channels: (2, 2),
        answer: Ok(()),
    };
    assert_eq!(card.trouble(), None);
}

#[test]
fn a_card_that_says_nothing_of_its_rate_runs_at_48_khz_and_refuses_another() {
    use paradiso_card_bridge::{BridgeConfig, BridgeError, Capacity, ClockPolicy, CARD_RATE};
    use std::net::Ipv4Addr;

    let mut card = OutsideCard {
        channels: (2, 2),
        answer: Ok(()),
    };
    assert_eq!(card.rate(), CARD_RATE);
    assert_eq!(card.set_rate(48_000), Ok(()));
    assert_eq!(
        card.set_rate(96_000),
        Err(CardError::refused(
            "this card runs at 48000 Hz only, not 96000 Hz"
        ))
    );
    // A bridge asked for a rate the card will not run at does not start:
    // it converts no rate. Refused before anything else is started.
    let mut config = BridgeConfig::new(
        Ipv4Addr::LOCALHOST,
        ClockPolicy::Mac,
        Capacity::new(1, 1).unwrap(),
    );
    config.rate = 96_000;
    let refused = Owned::new(card).start(config.clone()).err();
    assert_eq!(
        refused,
        Some(BridgeError::Card(
            "the card would not run at 96000 Hz (this card runs at 48000 Hz only, not 96000 Hz); \
             the bridge converts no rate"
                .into()
        ))
    );
    // A rate or packet time a bridge never runs at is refused by the
    // configuration's own check.
    config.rate = 32_000;
    assert!(matches!(config.check(), Err(BridgeError::Spec(_))));
    config.rate = 96_000;
    config.packet_time_us = 4000;
    assert!(matches!(config.check(), Err(BridgeError::Spec(_))));
    config.packet_time_us = 333;
    assert_eq!(config.check(), Ok(()));
    assert_eq!(config.format().unwrap().packet_frames(), 32);
}
