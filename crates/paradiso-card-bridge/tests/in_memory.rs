// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A host's test from outside the crate (feature `test-support`): a
//! bridge owned on the fake card, started in memory, fed and sent, and
//! stopped, with no sound device and no socket.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use paradiso_card_bridge::fake::{FakeHost, FakeNet};
use paradiso_card_bridge::{
    Bridge, BridgeConfig, BridgeError, Capacity, ClockPolicy, FeedSpec, SendSpec,
};

/// Waits until `done`, for up to 10 s (a bound a working bridge never
/// comes near).
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < give_up, "waited 10 s for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn config() -> BridgeConfig {
    let interface = Ipv4Addr::new(192, 0, 2, 1);
    BridgeConfig::new(interface, ClockPolicy::Mac, Capacity::new(2, 2).unwrap())
}

#[test]
fn a_host_runs_a_bridge_in_memory_from_own_to_stop() {
    let card = FakeHost::prepare();
    let mut owned = Bridge::<FakeHost>::own().unwrap();
    owned.set_channels(4, 4).unwrap();
    owned.set_names(&[(1, "Stage L".into())], &[]).unwrap();
    let net = FakeNet::new(&card);
    let bridge = owned.start_in_memory(config(), net.clone()).unwrap();

    let feed = bridge
        .add_feed(FeedSpec::new("Stage", vec![Some(0), Some(1)]))
        .unwrap();
    let send = bridge.add_send(SendSpec::new("Desk", vec![2, 3])).unwrap();
    wait_until("the send's packets", || {
        let state = bridge.state();
        state
            .sends
            .iter()
            .any(|(id, send_state)| *id == send && send_state.packets > 3)
    });
    let state = bridge.state();
    assert_eq!(state.feeds.len(), 1);
    assert_eq!(state.feeds[0].0, feed);
    assert_eq!(state.stopped, None);
    assert!(bridge.send_description(send).is_some());
    let _ = bridge.events();
    assert_eq!(card.dropped(), (false, false));

    assert_eq!(bridge.stop(), Ok(()));
    // The send withdrawn, then the card's real-time side, then its owner side.
    assert_eq!(card.release_order(), ["withdrawn Desk", "io", "host"]);
    assert_eq!(net.sends(), ["opened Desk", "withdrawn Desk"]);
    assert_eq!(card.input_names(), [(1, "Stage L".to_string())]);
}

#[test]
fn a_bridge_in_memory_refuses_a_policy_that_would_start_ptp() {
    let (host, card) = FakeHost::new();
    let owned = paradiso_card_bridge::Owned::new(host);
    let mut ptp = config();
    ptp.policy = ClockPolicy::ptp_or_mac(None);
    let refused = owned.start_in_memory(ptp, FakeNet::new(&card));
    assert_eq!(
        refused.err(),
        Some(BridgeError::Ptp(
            "a network in memory has no PTP service: start on ClockPolicy::Mac, the only policy \
             whose sends open in memory (or on ClockPolicy::StreamClock, with no sends)"
                .into()
        ))
    );
    // Nothing left holding the card.
    assert_eq!(card.dropped(), (true, false));
}
