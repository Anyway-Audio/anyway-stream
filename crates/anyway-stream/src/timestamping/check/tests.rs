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
    rx_filter: FILTER_ALL,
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
    assert_eq!((during, filter), (ON, FILTER_ALL));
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
fn a_card_that_is_on_is_another_programs_and_not_tested() {
    let one_step = CardSetting {
        tx_type: TX_ONESTEP_SYNC,
        rx_filter: FILTER_PTP_V2_L4_EVENT,
    };
    for on in [ON, one_step] {
        let control = control(on);
        let refused = with(&control, none, |_| -> io::Result<()> { panic!("sent") });
        assert!(
            matches!(refused, Err(LiveRefusal::SetOn(s)) if s == on),
            "{refused:?}"
        );
        assert!(control.sets.lock().unwrap().is_empty());
    }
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
    let events = CardSetting {
        tx_type: TX_ON,
        rx_filter: FILTER_PTP_V2_L4_EVENT,
    };
    let other = FakeControl::off();
    let (_, _, restored) = with(&other, none, |_| {
        *other.setting.lock().unwrap() = Some(events);
        Ok(())
    })
    .unwrap();
    assert_eq!(restored, Restored::LeftToAnother);
    assert_eq!(setting(&other), events);
    // A PTP program started and found the very setting this test made: left
    // on, as it may be using it.
    let same = FakeControl::off();
    let running = RefCell::new(PtpProgram::NoneSeen);
    let program = || *running.borrow();
    let (_, _, restored) = with(&same, program, |_| {
        *running.borrow_mut() = PtpProgram::OnThisCard;
        Ok(())
    })
    .unwrap();
    assert_eq!(restored, Restored::LeftOn);
    assert_eq!(setting(&same), ON);
}

#[test]
fn a_driver_that_answers_other_than_it_reads_back_is_no_other_program() {
    let control = FakeControl {
        replies: Some(CardSetting {
            tx_type: TX_ON,
            rx_filter: FILTER_ALL,
        }),
        ..FakeControl::off()
    };
    let (_, _, restored) = with(&control, none, |_| Ok(())).unwrap();
    assert_eq!(restored, Restored::PutBack);
    assert_eq!(setting(&control), OFF);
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
        "   sl  local_address rem_address   st\n  77: {}:{port:04X} 00000000:0000 07 0:0 0:0 0 0 \
         0 4711 2 0 0\n",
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
    // ptp4l -2 asks for every protocol, so any such socket may be one.
    assert_eq!(seen(&raw("0003", 2)), CardUnknown);
    assert_eq!(seen(&raw("0806", 2)), NoneSeen);
}

#[test]
fn a_ptp_process_is_enough_and_a_doctor_listening_is_none() {
    use PtpProgram::*;
    let mut quiet = lists(udp([0; 4], 5353), String::new());
    assert_eq!(seen(&quiet), NoneSeen);
    quiet.process = true;
    assert_eq!(seen(&quiet), CardUnknown);
    let mut doctor = lists(udp([224, 0, 1, 129], 319), igmp("eth0", [224, 0, 1, 129]));
    let named = |number: u32| {
        Some(format!(
            "Num RefCount Protocol Flags Type St Inode Path\n\
             0000000000000000: 00000002 00000000 00000000 0002 01 99 @{LISTENER}{number}\n"
        ))
    };
    doctor.unix = named(4711);
    assert_eq!(seen(&doctor), NoneSeen);
    doctor.unix = named(4712);
    assert_eq!(seen(&doctor), OnThisCard);
}

#[test]
fn a_vlan_shares_its_cards_clock_and_another_card_does_not() {
    let clock = |name: &str| match name {
        "eth0" | "eth0.3" => Some(0),
        "eth1" => Some(1),
        _ => None,
    };
    assert!(same_card("eth0.3", "eth0", &clock));
    assert!(same_card("eth0", "eth0.3", &clock));
    assert!(!same_card("eth0", "eth1", &clock));
    // Two without a clock are not one card for that.
    assert!(!same_card("veth0", "veth1", &clock));
    assert!(same_card("veth0", "veth0", &clock));
}

#[test]
fn a_program_that_starts_during_the_test_is_found_and_a_glimpse_is_not() {
    let looks = RefCell::new(0);
    let from = |n: u32| {
        *looks.borrow_mut() = 0;
        let looks = &looks;
        move || {
            *looks.borrow_mut() += 1;
            if *looks.borrow() >= n {
                PtpProgram::CardUnknown
            } else {
                PtpProgram::NoneSeen
            }
        }
    };
    assert!(watch(from(3), ms(1), &|| false));
    assert_eq!(*looks.borrow(), 3);
    let end = std::time::Instant::now() + ms(30);
    let done = || std::time::Instant::now() > end;
    assert!(!watch(from(u32::MAX), ms(1), &done));
    // Seen once and gone at the second look.
    let glimpse = RefCell::new(vec![PtpProgram::NoneSeen, PtpProgram::OnThisCard]);
    let look = || glimpse.borrow_mut().pop().unwrap();
    assert_eq!(surely(look, ms(1)), PtpProgram::NoneSeen);
    assert_eq!(
        surely(|| PtpProgram::OnThisCard, ms(1)),
        PtpProgram::OnThisCard
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_listener_is_known_by_its_sockets_number_while_it_lives() {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let number = super::super::linux::socket_number(&socket)
        .unwrap()
        .to_string();
    let read = |file: &str| std::fs::read_to_string(format!("/proc/net/{file}")).unwrap();
    let in_udp = read("udp");
    let line = in_udp
        .lines()
        .find(|line| line.split_whitespace().nth(9) == Some(&number));
    assert!(line.is_some(), "{number} in {in_udp}");
    let known = announce_listener(&socket).unwrap();
    assert!(listeners(&read("unix")).contains(&number.as_str()));
    drop(known);
    assert!(!listeners(&read("unix")).contains(&number.as_str()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_is_one_programs_at_a_time() {
    let name = format!("anyway-test-{}", std::process::id());
    let take = || super::super::linux::system_wide_name(&name);
    let held = take().unwrap();
    assert_eq!(take().unwrap_err().kind(), io::ErrorKind::AddrInUse);
    drop(held);
    assert!(take().is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn the_test_sends_no_further_than_this_network_and_not_to_itself() {
    let socket = test_socket(Ipv4Addr::LOCALHOST).unwrap();
    assert_eq!(socket.multicast_ttl_v4().unwrap(), 1);
    assert!(!socket.multicast_loop_v4().unwrap());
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
    let mut bond = full;
    assert!(!bond.several_cards());
    bond.driver = Some("bonding".into());
    assert!(bond.several_cards());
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

/// The kernel's own stamp of a departure is not the card's: loopback has no card.
#[cfg(target_os = "linux")]
#[test]
fn a_stamp_of_the_kernel_is_not_taken_for_the_cards() {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    super::super::linux::enable_timestamping(&socket, true).unwrap();
    let to = socket.local_addr().unwrap();
    let mut line = Socket {
        socket,
        start: std::time::Instant::now(),
    };
    // It is there, and passed over.
    line.socket.send_to(&[0; 44], to).unwrap();
    let taken = super::super::linux::tx_stamp(&line.socket, Duration::from_secs(1)).unwrap();
    assert!(taken.is_some_and(|s| s.software_ns.is_some() && s.hardware_ns.is_none()));
    line.socket.send_to(&[0; 44], to).unwrap();
    let until = line.now() + Duration::from_millis(100);
    assert_eq!(line.stamp(until).unwrap(), None);
}
