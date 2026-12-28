// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use anyway_stream::timestamping::{
    Capabilities, FILTER_PTP_V2_EVENT, FILTER_PTP_V2_L4_EVENT, SOF_RAW_HARDWARE, SOF_RX_HARDWARE,
    SOF_TX_HARDWARE,
};

use super::*;

const ON: CardSetting = CardSetting {
    tx_type: 1,
    rx_filter: FILTER_PTP_V2_EVENT,
};

/// A good card, changed by `edit`.
fn card(edit: impl FnOnce(&mut CardReport)) -> CardReport {
    let rx_filters = 1 | 1 << FILTER_ALL | 1 << FILTER_PTP_V2_L4_EVENT | 1 << FILTER_PTP_V2_EVENT;
    let mut card = CardReport {
        interface: "eth0".into(),
        driver: Some("macb".into()),
        kernel: Some("6.12.62".into()),
        capabilities: Ok(Capabilities {
            so_timestamping: SOF_TX_HARDWARE | SOF_RX_HARDWARE | SOF_RAW_HARDWARE,
            phc_index: Some(0),
            tx_types: 0b11,
            rx_filters,
        }),
        setting: Ok(OFF),
        clock: Some(Ok(())),
        ptp_program: PtpProgram::NoneSeen,
        link_up: Some(true),
    };
    edit(&mut card);
    card
}

fn around(os: &str, link: LinkKind, may_set: bool) -> Around<'_> {
    Around {
        name: "eth0",
        link,
        os,
        may_set,
        setcap: "sudo setcap cap_net_admin+ep /bin/anyway".into(),
    }
}

fn said(card: &CardReport, may_set: bool, arrivals: Arrivals, live: &Live) -> Check {
    let around = around("linux", LinkKind::Wired, may_set);
    let check = check(&around, Ok(card), arrivals, live);
    let data = check.data.as_deref().unwrap();
    assert_eq!(data.matches('{').count(), data.matches('}').count());
    check
}

fn heard(v2_0: (u32, u32), v2_1: (u32, u32)) -> Arrivals {
    let of = |(heard, stamped)| Heard { heard, stamped };
    Arrivals {
        v2_0: of(v2_0),
        v2_1: of(v2_1),
    }
}

#[test]
fn where_nothing_can_be_known_it_says_so() {
    for (os, words) in [("macos", "macOS does not say"), ("windows", "ask Windows")] {
        let error = std::io::Error::from(std::io::ErrorKind::Unsupported);
        let around = around(os, LinkKind::Wired, false);
        let live = Live::NotMade("no".into(), Restored::Untouched);
        let check = check(&around, Err(error), Arrivals::default(), &live);
        // Asked for and not made: the exit status shows it.
        assert_eq!(check.status, Status::Warn);
        assert!(check.summary.contains(words), "{}", check.summary);
        assert!(check.details[0].contains("not made"));
    }
}

#[test]
fn the_domain_is_never_0_nor_one_in_use() {
    assert_eq!(free_domain(&BTreeSet::new()), Some(100));
    assert_eq!(free_domain(&(0..=101).collect()), Some(102));
    assert_eq!(free_domain(&(100..=126).collect()), Some(64));
    assert_eq!(free_domain(&(0..=127).collect()), None);
}

#[test]
fn a_good_card_is_two_lines() {
    let check = said(&card(|_| {}), true, Arrivals::default(), &Live::NotAsked);
    assert_eq!((check.status, &check.fix), (Status::Ok, &None));
    assert_eq!(
        check.summary,
        "eth0 stamps PTP packets going out and coming in, with a clock of its own (/dev/ptp0, \
         driver macb, Linux 6.12.62)"
    );
    assert_eq!(
        check.details,
        [
            "PTP 2.0: yes; PTP 2.1: the driver does not say; no program holds its setting, which \
             is off"
        ]
    );
    let data = check.data.unwrap();
    assert!(data.contains("\"clock\":\"/dev/ptp0\""), "{data}");
    assert!(data.contains("\"missing_rights\":[]"), "{data}");
    assert!(data.ends_with("\"stamp_test\":null}"), "{data}");
}

#[test]
fn a_missing_right_comes_with_its_command() {
    let locked = card(|c| c.clock = Some(Err(Some(13))));
    let check = said(&locked, false, Arrivals::default(), &Live::NotAsked);
    assert_eq!(check.status, Status::Ok);
    let fix = check.fix.unwrap();
    assert!(fix.contains("sudo setcap cap_net_admin+ep /bin/anyway"));
    assert!(fix.contains("sudo chmod a+r /dev/ptp0"));
    assert!(check.details[1].contains("lacks a right"));
    // Set already, by another: no right to set it is needed.
    let held = card(|c| {
        c.setting = Ok(ON);
        c.ptp_program = PtpProgram::OnThisCard;
    });
    let check = said(&held, false, Arrivals::default(), &Live::NotAsked);
    assert_eq!(check.fix, None);
    assert!(check.details[0].contains("a PTP program on this card holds"));
}

#[test]
fn a_setting_held_in_a_way_the_clock_cannot_use_is_a_warning() {
    let one_step = card(|c| {
        c.setting = Ok(CardSetting { tx_type: 2, ..ON });
        c.ptp_program = PtpProgram::OnThisCard;
    });
    let check = said(&one_step, true, Arrivals::default(), &Live::NotAsked);
    assert_eq!(check.status, Status::Warn);
    assert!(check.fix.unwrap().contains("hwstamp_ctl -i eth0 -t 0 -r 0"));
}

#[test]
fn a_card_that_passes_over_2_1_shows() {
    let on = card(|c| c.setting = Ok(ON));
    let check = said(&on, true, heard((40, 40), (38, 0)), &Live::NotAsked);
    assert_eq!(check.status, Status::Warn);
    assert!(check.details[0]
        .starts_with("PTP 2.0: yes (40 heard, all stamped); PTP 2.1: NO (38 heard, none stamped)"));
    assert!(check.fix.unwrap().contains("hwstamp_ctl -i eth0 -t 1 -r 1"));
    // Too few to tell.
    let check = said(&on, true, heard((40, 40), (3, 0)), &Live::NotAsked);
    assert_eq!(check.status, Status::Ok);
    assert!(check.details[0].contains("the driver does not say (0 of 3 heard were stamped)"));
}

#[test]
fn a_card_without_a_clock_a_virtual_one_and_wifi() {
    let bare = |driver: &str| {
        card(|c| {
            c.capabilities = Ok(Capabilities::default());
            c.clock = None;
            c.driver = Some(driver.into());
        })
    };
    let say = |driver, link| {
        let card = bare(driver);
        let around = around("linux", link, false);
        check(&around, Ok(&card), Arrivals::default(), &Live::NotAsked)
    };
    let wired = say("r8152", LinkKind::Wired);
    assert_eq!(wired.status, Status::Ok);
    assert_eq!(
        wired.summary,
        "eth0 cannot stamp PTP packets (driver r8152, Linux 6.12.62); it has no clock of its own. \
         Anyway stamps in software"
    );
    let machine = say("virtio_net", LinkKind::Wired);
    assert_eq!(machine.status, Status::Skip);
    assert!(machine.summary.contains("is not visible from here"));
    let wifi = say("iwlwifi", LinkKind::Wireless);
    assert_eq!(wifi.status, Status::Skip);
    assert!(wifi.summary.contains("is Wi-Fi"));
}

#[test]
fn before_the_test_it_says_what_is_sent_and_how_to_put_the_card_back() {
    let text = notice(&card(|_| {}), 101);
    assert!(text.contains("sending 160 PTP Delay_Req messages"));
    assert!(text.contains("on domain 101"));
    assert!(text.contains("in 10 s"));
    assert!(text.contains("from off to (transmit 1, receive filter 6)"));
    assert!(text.ends_with("sudo hwstamp_ctl -i eth0 -t 0 -r 0"));
}

#[test]
fn stamps_late_and_missing_in_words() {
    let sends = |came, late, slowest| Sends {
        sent: 80,
        came,
        late,
        slowest,
    };
    let us = |us| Some(Duration::from_micros(us));
    assert_eq!(
        sends_words(sends(80, 0, us(412))),
        "80 sent, every stamp came, the slowest after 0.41 ms"
    );
    assert_eq!(
        sends_words(sends(78, 3, us(35_200))),
        "80 sent, 2 stamps did not come within 1 s, the slowest after 35 ms, 3 later than the \
         20 ms a clock here waits"
    );
    assert_eq!(sends_words(sends(0, 0, None)), "80 sent, NO stamp came");
}

#[test]
fn what_the_test_found_is_judged() {
    let sends = |came, late| Sends {
        sent: 80,
        came,
        late,
        slowest: (came > 0).then_some(Duration::from_millis(1)),
    };
    let judged = |v2_0, v2_1, restored| {
        let live = Live::Made(
            101,
            LiveReport {
                v2_0,
                v2_1,
                arrivals: Some(heard((4, 4), (0, 0))),
                rx_filter: FILTER_PTP_V2_L4_EVENT,
                restored,
            },
        );
        said(&card(|_| {}), true, Arrivals::default(), &live)
    };
    let good = judged(sends(80, 0), sends(80, 0), Restored::PutBack);
    assert_eq!((good.status, &good.fix), (Status::Ok, &None));
    assert!(good.details[0].contains("PTP 2.0: yes (4 heard, all stamped)"));
    assert_eq!(
        good.details[1],
        "stamp test, domain 101: 160 sent, every stamp came, the slowest after 1.00 ms; the \
         card's setting is as it was"
    );
    assert!(good.data.unwrap().contains("\"slowest_us\":1000"));
    let late = judged(sends(80, 2), sends(79, 0), Restored::PutBack);
    assert_eq!(late.status, Status::Warn);
    assert!(late.fix.unwrap().contains("driver"));
    let only_2_0 = judged(sends(80, 0), sends(0, 0), Restored::PutBack);
    assert_eq!(only_2_0.status, Status::Warn);
    assert!(only_2_0.details[1].contains("PTP 2.1: 80 sent, NO stamp came"));
    assert!(only_2_0.fix.unwrap().contains("--ptp-minor-version 0"));
    let none = judged(sends(0, 0), sends(0, 0), Restored::PutBack);
    assert_eq!(none.status, Status::Fail);
    let stuck = judged(sends(80, 0), sends(80, 0), Restored::Failed(OFF));
    assert_eq!(stuck.status, Status::Warn);
    assert!(stuck.details[1].contains("could NOT be put back"));
}

#[test]
fn a_test_not_made_is_a_warning_and_a_card_left_changed_has_its_command() {
    let after = |live: &Live| {
        let check = said(&card(|_| {}), true, Arrivals::default(), live);
        assert_eq!(check.status, Status::Warn, "{live:?}");
        (check.details[1].clone(), check.fix, check.data.unwrap())
    };
    let program = LiveRefusal::PtpProgram(PtpProgram::OnThisCard);
    let (line, fix, data) = after(&judged(101, "eth0", Err(program)));
    assert!(line.contains("NOT made") && line.contains("stop it first"));
    assert_eq!(fix, None);
    assert!(data.contains("\"setting_after\":\"untouched\""), "{data}");

    let down = || std::io::Error::from(std::io::ErrorKind::NetworkDown);
    for (restored, code) in [
        (Restored::Failed(OFF), "failed"),
        (Restored::LeftToAnother, "left-to-another"),
        (Restored::LeftOn, "left-on"),
    ] {
        let report = LiveReport {
            v2_0: good(80),
            v2_1: good(80),
            arrivals: None,
            rx_filter: FILTER_ALL,
            restored,
        };
        for outcome in [Err(LiveRefusal::Send(down(), restored)), Ok(report)] {
            let (line, fix, data) = after(&judged(101, "eth0", outcome));
            assert!(["NOT be put back", "NOT as it was", "left ON"]
                .iter()
                .any(|w| line.contains(w)));
            assert!(fix.unwrap().contains("sudo hwstamp_ctl -i eth0 -t 0 -r 0"));
            assert!(
                data.contains(&format!("\"setting_after\":\"{code}\"")),
                "{data}"
            );
        }
    }
    let (line, ..) = after(&judged(
        101,
        "eth0",
        Err(LiveRefusal::Started(Restored::PutBack)),
    ));
    assert!(line.contains("NOT finished") && line.contains("is as it was"));
}

fn good(sent: u32) -> Sends {
    Sends {
        sent,
        came: sent,
        late: 0,
        slowest: Some(Duration::from_millis(1)),
    }
}

#[test]
fn a_test_stopped_early_does_not_claim_more_than_it_saw() {
    let report = |v2_0, v2_1| LiveReport {
        v2_0,
        v2_1,
        arrivals: None,
        rx_filter: FILTER_ALL,
        restored: Restored::PutBack,
    };
    let none = judged(101, "eth0", Ok(report(Sends::default(), Sends::default())));
    let check = said(&card(|_| {}), true, Arrivals::default(), &none);
    assert_eq!(check.status, Status::Warn);
    assert!(check.details[1].contains("stopped before any stamp could be told"));
    assert!(!check.details[1].contains("every stamp came"));
    let some = judged(101, "eth0", Ok(report(good(10), good(9))));
    let check = said(&card(|_| {}), true, Arrivals::default(), &some);
    assert!(check.details[1].contains("stopped early, 19 sent, every stamp came"));
}

#[test]
fn the_test_begins_only_on_a_card_that_is_free_and_may_be_set() {
    let begin = |edit: fn(&mut CardReport), may_set| may_begin(&card(edit), may_set);
    assert_eq!(begin(|_| {}, true), Ok(()));
    let no = |edit, may_set, words: &str| {
        let why = begin(edit, may_set).unwrap_err();
        assert!(why.contains(words), "{why}");
    };
    no(|_| {}, false, "cap_net_admin");
    no(
        |c| c.ptp_program = PtpProgram::OnThisCard,
        true,
        "on this card",
    );
    no(
        |c| c.ptp_program = PtpProgram::CardUnknown,
        true,
        "may be on this card",
    );
    no(
        |c| c.setting = Ok(ON),
        true,
        "hwstamp_ctl -i eth0 -t 0 -r 0",
    );
    no(|c| c.link_up = Some(false), true, "no link");
    no(|c| c.clock = Some(Err(Some(13))), true, "/dev/ptpN");
    no(|c| c.driver = Some("bonding".into()), true, "several cards");
    no(
        |c| c.capabilities = Ok(Capabilities::default()),
        true,
        "no PTP hardware clock",
    );
}

#[test]
fn of_a_bond_nothing_is_claimed() {
    let bond = card(|c| c.driver = Some("bonding".into()));
    let check = said(&bond, true, Arrivals::default(), &Live::NotAsked);
    assert_eq!(check.status, Status::Skip);
    assert!(check
        .summary
        .starts_with("not known: eth0 joins several cards"));
}
