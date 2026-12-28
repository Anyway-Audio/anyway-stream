// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use super::super::service::tests::{caps, FakeCard, FakeControl, FakeState};
use super::super::{FILTER_PTP_V2_L4_SYNC, FILTER_SOME, TX_ONESTEP_SYNC};
use super::*;

const SOURCE: ptp::PortIdentity = ptp::PortIdentity {
    clock: ptp::ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
    port: 1,
};
const OFF: CardSetting = CardSetting {
    tx_type: TX_OFF,
    rx_filter: FILTER_NONE,
};
const ON: CardSetting = CardSetting {
    tx_type: TX_ON,
    rx_filter: FILTER_PTP_V2_L4_EVENT,
};

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// A line whose card stamps the `n`th departure `after(n)` later, or never.
struct FakeLine<F> {
    now: Duration,
    sent: Vec<Vec<u8>>,
    coming: Vec<(Duration, u32)>,
    after: F,
}

impl<F: Fn(u32) -> Option<Duration>> FakeLine<F> {
    fn new(after: F) -> Self {
        FakeLine {
            now: Duration::ZERO,
            sent: Vec::new(),
            coming: Vec::new(),
            after,
        }
    }
}

impl<F: Fn(u32) -> Option<Duration>> Line for FakeLine<F> {
    fn now(&self) -> Duration {
        self.now
    }
    fn send(&mut self, message: &[u8]) -> io::Result<()> {
        let n = self.sent.len() as u32;
        self.sent.push(message.to_vec());
        if let Some(after) = (self.after)(n) {
            self.coming.push((self.now + after, n));
            self.coming.sort();
        }
        Ok(())
    }
    fn stamp(&mut self, until: Duration) -> io::Result<Option<u32>> {
        match self.coming.first() {
            Some(&(at, key)) if at <= until => {
                self.now = self.now.max(at);
                self.coming.remove(0);
                Ok(Some(key))
            }
            _ => {
                self.now = until;
                Ok(None)
            }
        }
    }
}

fn measured(after: impl Fn(u32) -> Option<Duration>) -> [Sends; 2] {
    measure(&mut FakeLine::new(after), 101, SOURCE, &|| false).unwrap()
}

#[test]
fn what_is_sent_is_delay_reqs_of_both_versions_on_the_domain_given() {
    let mut line = FakeLine::new(|_| Some(ms(1)));
    let sends = measure(&mut line, 101, SOURCE, &|| false).unwrap();
    assert_eq!(line.sent.len() as u32, LIVE_MESSAGES);
    for (n, bytes) in line.sent.iter().enumerate() {
        let (header, message) = ptp::parse(bytes).unwrap();
        assert!(matches!(message, ptp::Message::DelayReq { .. }));
        assert_eq!((header.domain, header.source), (101, SOURCE));
        assert_eq!(bytes[1], if n % 2 == 0 { 0x02 } else { 0x12 });
        assert_eq!(header.sequence_id as usize, n);
    }
    let good = Sends {
        sent: 80,
        came: 80,
        late: 0,
        slowest: Some(ms(1)),
    };
    assert_eq!(sends, [good; 2]);
    assert_eq!(good.missing(), 0);
    // Not waited for longer than the last stamp.
    assert_eq!(line.now, LIVE_SPACING * (LIVE_MESSAGES - 1) + ms(1));
}

#[test]
fn late_stamps_are_counted_and_the_slowest_told() {
    // Later than the next sends, and out of their order.
    let [v0, v1] = measured(|n| {
        Some(match n {
            10 => ms(300),
            11 => ms(21),
            13 => ms(20),
            _ => ms(2),
        })
    });
    assert_eq!((v0.came, v0.late, v0.slowest), (80, 1, Some(ms(300))));
    assert_eq!((v1.came, v1.late, v1.slowest), (80, 1, Some(ms(21))));
    let both = v0.and(v1);
    assert_eq!((both.sent, both.late, both.missing()), (160, 2, 0));
    assert_eq!(both.slowest, Some(ms(300)));
}

#[test]
fn stamps_that_never_come_are_counted_by_version() {
    // A card that knows PTP 2.0 only.
    let [v0, v1] = measured(|n| (n % 2 == 0).then_some(ms(1)));
    assert_eq!((v0.missing(), v1.missing()), (0, 80));
    assert_eq!((v1.came, v1.slowest), (0, None));
    // The last ones too are given their second.
    let [v0, v1] = measured(|n| Some(if n > 157 { ms(900) } else { ms(1) }));
    assert_eq!((v0.missing(), v1.missing()), (0, 0));
    let [v0, v1] = measured(|n| (n < 158).then_some(ms(1)));
    assert_eq!((v0.missing(), v1.missing()), (1, 1));
}

#[test]
fn stopped_early_what_was_not_waited_for_is_not_called_missing() {
    let calls = RefCell::new(0);
    let stopped = || {
        *calls.borrow_mut() += 1;
        *calls.borrow() > 40
    };
    let mut line = FakeLine::new(|_| None);
    let [v0, v1] = measure(&mut line, 101, SOURCE, &stopped).unwrap();
    assert_eq!(line.sent.len(), 40);
    // 40 sent in 2.5 s: those of the last second are left out.
    let sent = v0.and(v1).sent;
    assert!((20..=28).contains(&sent), "{sent}");
    assert_eq!(v0.and(v1).missing(), sent);
}

fn control(setting: CardSetting) -> FakeControl {
    let control = FakeControl::off();
    *control.setting.lock().unwrap() = Some(setting);
    control
}

fn setting(control: &FakeControl) -> CardSetting {
    control.setting.lock().unwrap().unwrap()
}

fn clock(_: u32) -> io::Result<Box<dyn StampClock>> {
    Ok(Box::new(FakeCard {
        state: Arc::new(Mutex::new(FakeState::default())),
    }))
}

/// The test's frame over a fake card: `test` is given the filter.
fn with<T>(
    control: &FakeControl,
    program: impl Fn() -> PtpProgram,
    test: impl FnOnce(u32) -> io::Result<T>,
) -> Result<(T, u32, Restored), LiveRefusal> {
    with_the_card_set(
        caps(),
        || Box::new(control.clone()),
        clock,
        || Ok(()),
        program,
        test,
    )
}

fn none() -> PtpProgram {
    PtpProgram::NoneSeen
}

#[test]
fn a_card_that_was_off_is_set_and_put_back() {
    let control = FakeControl::off();
    let (during, filter, restored) = with(&control, none, |_| Ok(setting(&control))).unwrap();
    assert_eq!((during, filter), (ON, FILTER_PTP_V2_L4_EVENT));
    assert_eq!(restored, Restored::PutBack);
    assert_eq!(setting(&control), OFF);
    assert_eq!(*control.sets.lock().unwrap(), [ON, OFF]);
}

#[test]
fn it_is_put_back_when_the_sending_fails() {
    let control = FakeControl::off();
    let failed = with(&control, none, |_| {
        Err::<(), _>(io::Error::from(io::ErrorKind::NetworkUnreachable))
    });
    assert!(matches!(
        failed,
        Err(LiveRefusal::Send(_, Restored::PutBack))
    ));
    assert_eq!(setting(&control), OFF);
}

#[test]
fn a_card_that_stamps_already_is_not_touched() {
    let control = control(ON);
    let (_, _, restored) = with(&control, none, |_| Ok(())).unwrap();
    assert_eq!(restored, Restored::Untouched);
    assert!(control.sets.lock().unwrap().is_empty());
}

#[test]
fn nothing_is_set_while_a_ptp_program_runs_on_the_card() {
    for seen in [PtpProgram::OnThisCard, PtpProgram::CardUnknown] {
        let control = FakeControl::off();
        let refused = with(&control, || seen, |_| -> io::Result<()> { panic!("sent") });
        assert!(matches!(refused, Err(LiveRefusal::PtpProgram(p)) if p == seen));
        assert!(control.sets.lock().unwrap().is_empty());
    }
}

#[test]
fn a_setting_this_test_cannot_use_is_left_to_the_program_that_made_it() {
    let one_step = CardSetting {
        tx_type: TX_ONESTEP_SYNC,
        rx_filter: FILTER_PTP_V2_L4_EVENT,
    };
    let control = control(one_step);
    let refused = with(&control, none, |_| -> io::Result<()> { panic!("sent") });
    let why = Refusal::SetByAnotherProgram(one_step);
    assert!(
        matches!(refused, Err(LiveRefusal::Card(w, Restored::Untouched)) if w == why),
        "{refused:?}"
    );
    assert_eq!(setting(&control), one_step);
}

#[test]
fn a_missing_right_is_told_and_changes_nothing() {
    let control = FakeControl {
        refuse: true,
        ..FakeControl::off()
    };
    let refused = with(&control, none, |_| -> io::Result<()> { panic!("sent") });
    assert!(matches!(
        refused,
        Err(LiveRefusal::Card(
            Refusal::NotPermitted,
            Restored::Untouched
        ))
    ));
    assert_eq!(setting(&control), OFF);
}

#[test]
fn a_driver_that_gives_less_than_asked_is_put_back_too() {
    let control = FakeControl {
        gives: Some(CardSetting {
            tx_type: TX_ON,
            rx_filter: FILTER_PTP_V2_L4_SYNC,
        }),
        ..FakeControl::off()
    };
    let refused = with(&control, none, |_| -> io::Result<()> { panic!("sent") });
    assert!(matches!(
        refused,
        Err(LiveRefusal::Card(
            Refusal::DriverRefused(None),
            Restored::PutBack
        ))
    ));
    assert_eq!(setting(&control), OFF);
}

#[test]
fn what_another_program_did_meanwhile_is_left_to_it() {
    // It set the card otherwise.
    let all = CardSetting {
        tx_type: TX_ON,
        rx_filter: FILTER_ALL,
    };
    let other = FakeControl::off();
    let (_, _, restored) = with(&other, none, |_| {
        *other.setting.lock().unwrap() = Some(all);
        Ok(())
    })
    .unwrap();
    assert_eq!(restored, Restored::LeftToAnother);
    assert_eq!(setting(&other), all);
    // It began to use the very setting this test made.
    let same = FakeControl::off();
    let running = RefCell::new(PtpProgram::NoneSeen);
    let program = || *running.borrow();
    let (_, _, restored) = with(&same, program, |_| {
        *running.borrow_mut() = PtpProgram::OnThisCard;
        Ok(())
    })
    .unwrap();
    assert_eq!(restored, Restored::LeftToAnother);
    assert_eq!(setting(&same), ON);
}

#[test]
fn arrivals_are_counted_by_version_and_only_what_the_filter_names() {
    let of = |n| message(n, 0, SOURCE);
    let mut arrivals = Arrivals::default();
    for n in 0..10 {
        arrivals.note(FILTER_PTP_V2_L4_EVENT, &of(n), n % 2 == 0);
    }
    assert_eq!((arrivals.v2_0.heard, arrivals.v2_0.stamped), (5, 5));
    assert_eq!((arrivals.v2_1.heard, arrivals.v2_1.stamped), (5, 0));
    // A filter for Syncs names no Delay_Req; neither a short message nor
    // PTP version 1 is counted.
    let before = arrivals;
    arrivals.note(FILTER_PTP_V2_L4_SYNC, &of(0), false);
    arrivals.note(FILTER_ALL, &of(0)[..20], false);
    let mut v1 = of(0);
    v1[1] = 1;
    arrivals.note(FILTER_ALL, &v1, false);
    assert_eq!(arrivals, before);
    assert_eq!(arrivals.and(before).v2_1.heard, 10);
}

#[test]
fn a_filter_for_version_2_does_not_promise_2_1() {
    use Takes::*;
    assert_eq!(filter_versions(FILTER_ALL), (Yes, Yes));
    assert_eq!(filter_versions(FILTER_PTP_V2_EVENT), (Yes, NotStated));
    assert_eq!(filter_versions(FILTER_PTP_V2_L4_EVENT), (Yes, NotStated));
    assert_eq!(filter_versions(FILTER_SOME), (NotStated, NotStated));
    assert_eq!(filter_versions(FILTER_NONE), (No, No));
}

// ------------------------------------------------ who else is on the card

/// An address as this machine's kernel prints it in those lists.
fn hex(address: [u8; 4]) -> String {
    format!("{:08X}", u32::from_ne_bytes(address))
}

fn udp(address: [u8; 4], port: u16) -> String {
    format!(
        "   sl  local_address rem_address   st\n  77: {}:{port:04X} 00000000:0000 07 0:0\n",
        hex(address)
    )
}

fn igmp(interface: &str, group: [u8; 4]) -> String {
    format!(
        "Idx\tDevice    : Count Querier\tGroup    Users Timer\tReporter\n\
         1\tlo        :     1      V3\n\t\t\t\t{}     1 0:00000000\t\t0\n\
         2\t{interface:<10}:     2      V3\n\t\t\t\t{}     1 0:00000000\t\t0\n",
        hex([224, 0, 0, 1]),
        hex(group)
    )
}

fn seen(lists: &Lists) -> PtpProgram {
    ptp_program(
        lists,
        &|name| name == "eth0" || name == "eth0.3",
        &|address| address == Ipv4Addr::new(192, 0, 2, 10),
        &|index| (index == 2).then(|| "eth0".to_string()),
    )
}

fn lists(udp: String, igmp: String) -> Lists {
    Lists {
        udp: Some(udp),
        igmp: Some(igmp),
        ..Lists::default()
    }
}

#[test]
fn a_ptp_program_is_found_by_its_port_and_group() {
    const ANY: [u8; 4] = [0; 4];
    const PTP: [u8; 4] = [224, 0, 1, 129];
    use PtpProgram::*;
    // The group on the card itself, on a VLAN of it, on another card.
    assert_eq!(seen(&lists(udp(ANY, 319), igmp("eth0", PTP))), OnThisCard);
    assert_eq!(seen(&lists(udp(PTP, 319), igmp("eth0.3", PTP))), OnThisCard);
    assert_eq!(seen(&lists(udp(ANY, 319), igmp("eth1", PTP))), NoneSeen);
    assert_eq!(
        seen(&lists(udp(ANY, 319), igmp("eth0", [224, 0, 0, 107]))),
        OnThisCard
    );
    // On the port with no group: whose card, nobody says.
    let other = igmp("eth0", [224, 0, 0, 251]);
    assert_eq!(seen(&lists(udp(ANY, 319), other.clone())), CardUnknown);
    // By address.
    let here = udp([192, 0, 2, 10], 319);
    assert_eq!(seen(&lists(here, other.clone())), OnThisCard);
    let there = udp([198, 51, 100, 7], 319);
    assert_eq!(seen(&lists(there, other.clone())), NoneSeen);
    // Another port, and nothing readable.
    assert_eq!(seen(&lists(udp(ANY, 5353), other)), NoneSeen);
    assert_eq!(seen(&Lists::default()), CardUnknown);
}

#[test]
fn a_ptp_program_is_found_on_ipv6_and_straight_over_ethernet() {
    use PtpProgram::*;
    let quiet = lists(udp([0; 4], 5353), String::new());
    let v6 = |group: &str| Lists {
        udp6: Some(format!(
            "  sl  local_address\n 5: {}:013F {}:0000 07\n",
            "0".repeat(32),
            "0".repeat(32)
        )),
        igmp6: Some(format!("2    eth0            {group}     1 00000004 0\n")),
        ..quiet.clone()
    };
    assert_eq!(seen(&v6("ff0e0000000000000000000000000181")), OnThisCard);
    assert_eq!(seen(&v6("ff02000000000000000000000000006b")), OnThisCard);
    assert_eq!(seen(&v6("ff0200000000000000000000000000fb")), CardUnknown);
    let raw = |proto: &str, index: u32| Lists {
        packet: Some(format!(
            "sk RefCnt Type Proto  Iface R Rmem User Inode\n\
             00000000fa87b64e 3      3    {proto}   {index}     1 0      0      1\n"
        )),
        ..quiet.clone()
    };
    assert_eq!(seen(&raw("88f7", 2)), OnThisCard);
    assert_eq!(seen(&raw("88f7", 0)), CardUnknown);
    assert_eq!(seen(&raw("0003", 2)), NoneSeen);
}

// ------------------------------------------------------------ the report

fn report(capabilities: Capabilities, setting: CardSetting) -> CardReport {
    CardReport {
        interface: "eth0".into(),
        driver: None,
        kernel: None,
        capabilities: Ok(capabilities),
        setting: Ok(setting),
        clock: Some(Ok(())),
        ptp_program: PtpProgram::NoneSeen,
        link_up: Some(true),
    }
}

#[test]
fn a_report_says_what_the_clock_would_do() {
    let full = report(caps(), OFF);
    assert!(full.stamps_sent() && full.stamps_received() && full.can_stamp_every_packet());
    assert_eq!(full.set_on(), None);
    assert_eq!(full.plan().unwrap().set, Some(ON));
    assert_eq!(report(caps(), ON).set_on(), Some(ON));
    assert_eq!(report(caps(), ON).plan().unwrap().set, None);
    // Arrivals only.
    let deaf = Capabilities {
        tx_types: 1 << TX_OFF,
        ..caps()
    };
    let half = report(deaf, OFF);
    assert!(!half.stamps_sent() && half.stamps_received());
    assert_eq!(half.plan(), Err(Refusal::NotOffered));
}

#[cfg(target_os = "linux")]
#[test]
fn loopback_has_no_clock_and_is_never_tested_live() {
    let interface = Ipv4Addr::LOCALHOST;
    let lo = inspect(interface).unwrap();
    assert_eq!((lo.interface.as_str(), lo.clock.is_none()), ("lo", true));
    assert!(!lo.stamps_sent() && !lo.stamps_received());
    assert!(lo.kernel.is_some_and(|k| !k.is_empty()));
    assert!(matches!(
        live(interface, 101, &|| false),
        Err(LiveRefusal::Card(Refusal::NotOffered, Restored::Untouched))
    ));
    assert!(matches!(
        live(interface, 0, &|| false),
        Err(LiveRefusal::Domain(0))
    ));
    assert!(inspect(Ipv4Addr::new(192, 0, 2, 254)).is_err());
}
