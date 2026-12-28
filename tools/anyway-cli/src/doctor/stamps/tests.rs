// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use anyway_stream::timestamping::{
    Capabilities, FILTER_PTP_V2_EVENT, FILTER_PTP_V2_L4_EVENT, SOF_RAW_HARDWARE, SOF_RX_HARDWARE,
    SOF_TX_HARDWARE,
};

use super::*;

const OFF: CardSetting = CardSetting {
    tx_type: 0,
    rx_filter: 0,
};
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
        let live = Live::NotMade("no".into());
        let check = check(&around, Err(error), Arrivals::default(), &live);
        assert_eq!(check.status, Status::Skip);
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
    let text = notice(&card(|c| c.setting = Ok(ON)), 101);
    assert!(text.ends_with("its setting is not touched."));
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
fn a_refused_test_says_why_and_what_became_of_the_setting() {
    let program = LiveRefusal::PtpProgram(PtpProgram::OnThisCard);
    assert!(refusal_words("eth0", &program).contains("stop it first"));
    let failed = LiveRefusal::Send(
        std::io::Error::from(std::io::ErrorKind::NetworkDown),
        Restored::Failed(OFF),
    );
    let words = refusal_words("eth0", &failed);
    assert!(words.contains("could NOT be put back: sudo hwstamp_ctl -i eth0 -t 0 -r 0"));
    let refused = LiveRefusal::Card(Refusal::NotOffered, Restored::Untouched);
    assert!(!refusal_words("eth0", &refused).contains("setting"));
}
