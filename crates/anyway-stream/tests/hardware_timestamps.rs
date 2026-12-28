// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The PTP service's choice of timestamps on a card without a hardware
//! clock (a veth pair, which CI makes): hardware stamps are refused and
//! software ones used when they are wanted where offered, and the service
//! does not start when they are required. Set
//! `ANYWAY_STREAM_VETH_TESTS=ADDRESS_A,ADDRESS_B` (the two ends'
//! addresses); binds the PTP ports, so needs root or
//! `cap_net_bind_service`.
//!
//! And, on a machine with a card that has one (`ANYWAY_STREAM_HW_TESTS`
//! set to the address of its interface), that it is chosen.

use std::net::Ipv4Addr;

use anyway_stream::ptp_service::{
    HardwareRefusal, HardwareTimestamps, PtpConfig, PtpService, Timestamping,
};

fn addresses(variable: &str) -> Option<Vec<Ipv4Addr>> {
    let Ok(value) = std::env::var(variable) else {
        eprintln!("{variable} not set: skipped");
        return None;
    };
    Some(
        value
            .split(',')
            .map(|a| a.parse().expect("an IPv4 address"))
            .collect(),
    )
}

#[test]
#[ignore = "needs a veth pair: set ANYWAY_STREAM_VETH_TESTS"]
fn on_a_card_without_a_hardware_clock_software_stamps_are_used_or_the_start_refused() {
    let Some(addresses) = addresses("ANYWAY_STREAM_VETH_TESTS") else {
        return;
    };
    let address = addresses[0];
    let (caps, _) = anyway_stream::timestamping::card(address).unwrap();
    assert!(!caps.hardware());
    // A test domain, following only.
    let mut config = PtpConfig::follow(101);
    let service = PtpService::start_with(address, config).unwrap();
    assert_eq!(
        service.hardware_refusal(),
        Some(HardwareRefusal::NotOffered)
    );
    assert_ne!(service.timestamping(), Timestamping::Hardware);
    assert!(service.hardware_status().is_none());
    drop(service);
    config.hardware_timestamps = HardwareTimestamps::Off;
    let service = PtpService::start_with(address, config).unwrap();
    assert_eq!(service.hardware_refusal(), Some(HardwareRefusal::Off));
    drop(service);
    config.hardware_timestamps = HardwareTimestamps::Required;
    let refused = PtpService::start_with(address, config)
        .err()
        .expect("refused");
    assert_eq!(refused.kind(), std::io::ErrorKind::Unsupported);
    assert!(
        refused
            .to_string()
            .contains("hardware timestamps were required"),
        "{refused}"
    );
}

/// What `anyway doctor` reads of such a card: no clock and no stamps, its
/// driver, who else is on it; and the live test is refused, with nothing
/// sent.
#[test]
#[ignore = "needs a veth pair: set ANYWAY_STREAM_VETH_TESTS"]
fn a_card_without_a_clock_is_said_to_have_none_and_is_not_tested() {
    use anyway_stream::timestamping::check::{self, LiveRefusal, PtpProgram, Restored};
    let Some(addresses) = addresses("ANYWAY_STREAM_VETH_TESTS") else {
        return;
    };
    let read = |n: usize| check::inspect(addresses[n]).unwrap();
    let card = read(0);
    assert_eq!(card.driver.as_deref(), Some("veth"));
    assert_eq!((card.clock, card.link_up), (None, Some(true)));
    assert!(!card.stamps_sent() && !card.stamps_received());
    assert!(matches!(
        check::live(addresses[0], 101, &|| false),
        Err(LiveRefusal::Card(
            HardwareRefusal::NotOffered,
            Restored::Untouched
        ))
    ));
    // A PTP clock on one end is seen there, not on the other.
    assert_eq!(read(0).ptp_program, PtpProgram::NoneSeen);
    let service = PtpService::start_with(addresses[0], PtpConfig::follow(101)).unwrap();
    assert_eq!(read(0).ptp_program, PtpProgram::OnThisCard);
    assert_eq!(read(1).ptp_program, PtpProgram::NoneSeen);
    drop(service);
    // Its threads close their sockets a moment after.
    let gone = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(20));
        read(0).ptp_program == PtpProgram::NoneSeen
    });
    assert!(gone);
}

#[test]
#[ignore = "needs a card with a PTP hardware clock: set ANYWAY_STREAM_HW_TESTS"]
fn on_a_card_with_a_hardware_clock_its_stamps_are_used() {
    let Some(addresses) = addresses("ANYWAY_STREAM_HW_TESTS") else {
        return;
    };
    let address = addresses[0];
    let (caps, setting) = anyway_stream::timestamping::card(address).unwrap();
    eprintln!("capabilities {caps:?}, set {setting:?}");
    assert!(caps.hardware(), "this card offers no hardware stamps");
    let mut config = PtpConfig::follow(101);
    config.hardware_timestamps = HardwareTimestamps::Required;
    let service = PtpService::start_with(address, config)
        .expect("hardware stamps (needs cap_net_admin unless the card is set up already)");
    assert_eq!(service.timestamping(), Timestamping::Hardware);
    let status = service.hardware_status().unwrap();
    eprintln!("{status:?}");
    assert_eq!(Some(status.phc_index), caps.phc_index);
}

/// A card that passes over PTP 2.1, as a Raspberry Pi 5's does under a
/// filter of "PTP version 2" (made up here: `timestamping::pretend`),
/// following a leader of PTP 2.1 on another machine: one in a network
/// namespace of its own. `scripts/card-stamps-lab.sh` makes both and sets
/// `ANYWAY_STREAM_CARD_TESTS` to this end's address.
#[cfg(all(feature = "test-hooks", target_os = "linux"))]
#[test]
#[ignore = "needs a PTP 2.1 leader beyond a veth pair: scripts/card-stamps-lab.sh"]
fn a_card_that_passes_over_ptp_2_1_follows_a_leader_of_it() {
    use anyway_stream::timestamping::{
        pretend, CardSetting, HardwareStatus, FILTER_ALL, FILTER_PTP_V2_EVENT,
    };
    use std::time::{Duration, Instant};

    let Some(addresses) = addresses("ANYWAY_STREAM_CARD_TESTS") else {
        return;
    };
    let setting = |tx_type, rx_filter| CardSetting { tx_type, rx_filter };
    let (off, events, all) = (
        setting(0, 0),
        setting(1, FILTER_PTP_V2_EVENT),
        setting(1, FILTER_ALL),
    );
    let start = |hardware_timestamps| {
        let mut config = PtpConfig::follow(101);
        config.hardware_timestamps = hardware_timestamps;
        PtpService::start_with(addresses[0], config).unwrap()
    };
    // How long until it is locked and the card is as `well` says.
    let until = |service: &PtpService, well: &dyn Fn(HardwareStatus) -> bool| {
        let begun = Instant::now();
        loop {
            let card = service.hardware_status().unwrap();
            if service.status().locked() && well(card) {
                eprintln!("after {:.1} s: {card:?}", begun.elapsed().as_secs_f64());
                return;
            }
            // (The leader itself listens for a while before it leads.)
            assert!(begun.elapsed() < Duration::from_secs(40), "{card:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let by_card = |card: HardwareStatus| !card.fallen_back && !card.failing;

    // Off: asked for every packet at once, none lost, and put back.
    let card = pretend::put_in(off, true);
    let service = start(HardwareTimestamps::Required);
    assert_eq!(card.setting(), all);
    until(&service, &by_card);
    assert_eq!(service.hardware_status().unwrap().rx_unstamped, 0);
    drop(service);
    assert_eq!(card.setting(), off);

    // Set by another program: kept, until it passes over the leader.
    for request in [HardwareTimestamps::Auto, HardwareTimestamps::Required] {
        let card = pretend::put_in(events, true);
        let service = start(request);
        assert_eq!(card.setting(), events);
        until(&service, &by_card);
        assert_eq!(card.setting(), all);
        drop(service);
        assert_eq!(card.setting(), events);
    }

    // No such filter: software stamps, with the reason, and the card alone.
    let card = pretend::put_in(events, false);
    let service = start(HardwareTimestamps::Auto);
    until(&service, &|card| card.fallen_back);
    let status = service.hardware_status().unwrap();
    assert_eq!(
        status.why,
        Some(HardwareRefusal::ArrivalsUnstamped { minor: 1 })
    );
    std::thread::sleep(Duration::from_secs(5));
    assert!(service.status().locked());
    assert_eq!(service.hardware_status().unwrap().fallbacks, 1);
    assert_eq!(card.setting(), events);
    drop(service);

    // The card's clock cannot be read any more, and then can again.
    let card = pretend::put_in(off, true);
    let service = start(HardwareTimestamps::Auto);
    until(&service, &by_card);
    card.set_unreadable(true);
    until(&service, &|card| card.fallen_back);
    let why = service.hardware_status().unwrap().why;
    assert_eq!(why, Some(HardwareRefusal::ClockUnreadable(None)));
    std::thread::sleep(Duration::from_secs(5));
    assert!(service.status().locked());
    card.set_unreadable(false);
    until(&service, &by_card);
}

/// That leader, on domain 101, until it is stopped.
#[cfg(all(feature = "test-hooks", target_os = "linux"))]
#[test]
#[ignore = "the far end of scripts/card-stamps-lab.sh"]
fn lead_with_ptp_2_1() {
    use anyway_stream::ptp_service::PtpOptions;
    let Some(addresses) = addresses("ANYWAY_STREAM_CARD_LEADER") else {
        return;
    };
    // Whatever the link: a veth pair is not known to be wired.
    let mut options = PtpOptions::follow(101);
    (options.grandmaster, options.priority1) = (true, 100);
    options.ptp_minor_version = 1;
    let _service = PtpService::start(addresses[0], options).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(300));
}
