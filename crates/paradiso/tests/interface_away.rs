// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream sent and received on loopback while the interface "goes away"
//! and comes back, by the test hook `paradiso::link::set_away_for_test`:
//! the hook makes the interface's address read as gone and its sends fail
//! as from a vanished interface. The receive, once two looks have missed
//! the address, holds; back, it leaves and joins the stream's group again
//! by itself. The hook does not stop delivery: the gap is the sender's,
//! which holds while its sends fail.
//!
//! What only a real adapter pulled and put back can show: that the system
//! drops the memberships, which errors its sends give, and that the
//! address list changes as the hook pretends (see `paradiso::link`).
//!
//! Loopback only, whatever `PARADISO_TEST_INTERFACE` says: the hook is for
//! the whole process, and this test sends audio and announcements.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use paradiso::anchor::ReceiveEvent;
use paradiso::clock::ClockModel;
use paradiso::link;
use paradiso::net;
use paradiso::receive_session::{ReceiveOptions, ReceiveSession};
use paradiso::send_session::{SendConfig, SendSession, Tone};

fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 251);
    let Ok(listener) = net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(Ipv4Addr::LOCALHOST, 0, 0) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        let _ = sender.send_to(b"probe", (group, port));
        if listener.recv(&mut buf).is_ok_and(|length| length == 5) {
            return true;
        }
    }
    false
}

/// Sends for `ms` milliseconds, paced as the stream is.
fn send_for(session: &mut SendSession, tone: &mut Tone, ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        session.send_next(tone);
    }
}

#[test]
fn a_stream_held_while_its_interface_is_away_comes_back_by_itself_with_nothing_lost() {
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let interface = Ipv4Addr::LOCALHOST;
    let mut config = SendConfig::new("interface away", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 81));
    let model = ClockModel::fixed(net::local_now_ns(), 1_797_000_000_000_000_000);
    let mut sender = SendSession::open(interface, config, None, model).unwrap();
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let options = ReceiveOptions {
        stream_clock: true,
        ..ReceiveOptions::default()
    };
    let receiver = ReceiveSession::start(interface, sender.stream(), None, options).unwrap();
    let anchor = receiver.anchor();
    send_for(&mut sender, &mut tone, 1_000);
    let before = receiver.counts();
    assert!(before.packets > 500, "{before:?}");

    // Gone for 3 s: the sender holds, the receive is told within a second.
    link::set_away_for_test(interface, true);
    send_for(&mut sender, &mut tone, 1_500);
    assert!(sender.interface_away());
    assert!(anchor.away(), "the playout holds while away");
    send_for(&mut sender, &mut tone, 1_500);
    let announced = sender.announced();
    link::set_away_for_test(interface, false);
    send_for(&mut sender, &mut tone, 2_000);

    assert!(!sender.interface_away());
    assert_eq!(sender.away_times(), 1);
    // About 3000 packets of 1 ms held, give or take a busy machine.
    let held = sender.away_packets();
    assert!((2_500..=3_100).contains(&held), "{held} held");
    // Announced again as soon as it was back.
    assert!(sender.announced() > announced);
    assert!(!anchor.away());
    let mut cursor = 0;
    let events = receiver.events(&mut cursor);
    assert!(events.contains(&ReceiveEvent::InterfaceGone), "{events:?}");
    let away_ns = events.iter().find_map(|event| match event {
        ReceiveEvent::InterfaceBack { away_ns } => Some(*away_ns),
        _ => None,
    });
    let away_ns = away_ns.unwrap_or_else(|| panic!("never back: {events:?}"));
    assert!(
        (1_000_000_000..5_000_000_000).contains(&away_ns),
        "{away_ns}"
    );
    let counts = receiver.counts();
    // What was not heard is the interface's, not loss, and the stream
    // carried on: no restart.
    assert_eq!(counts.lost, 0, "{counts:?}");
    assert!(counts.away >= held, "{counts:?}");
    assert_eq!(counts.restarts(), 0, "{counts:?}");
    assert!(counts.packets > before.packets + 1_000, "{counts:?}");
}
