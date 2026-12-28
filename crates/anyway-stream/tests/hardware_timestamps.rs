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
