// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The `stamps` check: whether the network card stamps PTP packets itself,
//! and why not. What it says is read by [`anyway_stream::timestamping::check`],
//! which decides as the running clock does.
//!
//! Without `--stamp-test` nothing is sent and nothing set. A card already
//! set to stamp is listened to, so that a card passing over PTP 2.1 shows.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::time::Duration;

use anyway_stream::net::LinkKind;
use anyway_stream::timestamping::check::{
    self, Arrivals, CardReport, Heard, LiveRefusal, LiveReport, PtpProgram, Restored, Sends, Takes,
};
use anyway_stream::timestamping::{CardSetting, Refusal, FILTER_ALL};

use super::report::{json_string, Check, Status};

/// Unstamped arrivals of one version, none stamped, that show a card passes
/// it over: as many as the clock takes to act on them.
const PASSED_OVER: u32 = 8;

/// Drivers of cards that a hypervisor or this system makes up: what the real
/// card does cannot be seen through them.
const VIRTUAL_DRIVERS: [&str; 8] = [
    "virtio_net",
    "vmxnet3",
    "hv_netvsc",
    "vif",
    "veth",
    "tun",
    "bridge",
    "macvlan",
];

/// The live test: not asked for, not made (why), or what it found.
#[derive(Debug)]
pub(crate) enum Live {
    NotAsked,
    NotMade(String),
    Made(u8, LiveReport),
}

/// What the check is told beside the card's own report.
pub(crate) struct Around<'a> {
    pub(crate) name: &'a str,
    pub(crate) link: LinkKind,
    /// The system, as `std::env::consts::OS` names it.
    pub(crate) os: &'a str,
    /// Whether this program may set the card (`cap_net_admin`).
    pub(crate) may_set: bool,
    /// The `setcap` line that gives every right at once.
    pub(crate) setcap: String,
}

/// The domains tried for the live test: none that a profile starts from
/// (0 for most, 20 for gPTP, 24 to 63 for telecom, 127 for ST 2059-2), nor
/// the low ones people choose by hand.
fn candidates() -> impl Iterator<Item = u8> {
    (100..=126).chain(64..=99)
}

/// A domain for the live test that nobody uses, or `None`.
pub(crate) fn free_domain(in_use: &BTreeSet<u8>) -> Option<u8> {
    candidates().find(|domain| !in_use.contains(domain))
}

/// What is said before the live test sends anything.
pub(crate) fn notice(card: &CardReport, domain: u8) -> String {
    let set = card.plan().ok().and_then(|plan| plan.set);
    let setting = match (set, card.setting) {
        (Some(new), Ok(old)) => format!(
            "The card's stamp setting goes from {} to {} for the test and is then put back; on \
             some cards that drops the link for a moment. Should this program be killed, put it \
             back with: {}",
            setting_numbers(old),
            setting_numbers(new),
            hwstamp(&card.interface, old)
        ),
        _ => "The card is set to stamp already, and its setting is not touched.".into(),
    };
    format!(
        "Stamp test on {}: sending {} PTP Delay_Req messages, half PTP 2.0 and half 2.1, to \
         224.0.1.129 UDP port 319 on domain {domain}, which nobody was heard to use, in {} s. \
         They cross no router, and no clock follows or answers them. {setting}",
        card.interface,
        check::LIVE_MESSAGES,
        (check::LIVE_SPACING * check::LIVE_MESSAGES).as_secs(),
    )
}

fn setting_numbers(setting: CardSetting) -> String {
    if setting.tx_type == 0 && setting.rx_filter == 0 {
        "off".into()
    } else {
        format!(
            "(transmit {}, receive filter {})",
            setting.tx_type, setting.rx_filter
        )
    }
}

fn hwstamp(name: &str, setting: CardSetting) -> String {
    format!(
        "sudo hwstamp_ctl -i {name} -t {} -r {}",
        setting.tx_type, setting.rx_filter
    )
}

fn ms(time: Duration) -> String {
    let ms = time.as_secs_f64() * 1e3;
    if ms < 10.0 {
        format!("{ms:.2} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

/// Why the live test was refused or broke off.
pub(crate) fn refusal_words(name: &str, refusal: &LiveRefusal) -> String {
    let (why, restored) = match refusal {
        LiveRefusal::PtpProgram(PtpProgram::OnThisCard) => (
            "a PTP program runs on this card, and the test would disturb it: stop it first"
                .to_string(),
            None,
        ),
        LiveRefusal::PtpProgram(_) => (
            "a PTP program runs on this machine and its card could not be told: stop it first"
                .to_string(),
            None,
        ),
        LiveRefusal::Domain(domain) => (format!("domain {domain} is not for tests"), None),
        LiveRefusal::NoLink => (
            "no link: plug in a cable, or nothing leaves the card".to_string(),
            None,
        ),
        LiveRefusal::Card(why, restored) => (why.explain(), Some(restored)),
        LiveRefusal::Send(error, restored) => (format!("sending failed ({error})"), Some(restored)),
        _ => ("refused".to_string(), None),
    };
    match restored.and_then(|r| restored_words(name, r)) {
        Some(more) => format!("{why}; {more}"),
        None => why,
    }
}

/// What to know of the card's setting after the test, unless it is as it
/// was.
fn restored_words(name: &str, restored: &Restored) -> Option<String> {
    match restored {
        Restored::Untouched | Restored::PutBack => None,
        Restored::LeftToAnother => Some(
            "another program took the card's setting meanwhile, and it is left to that program"
                .into(),
        ),
        Restored::Failed(before) => Some(format!(
            "the card's setting could NOT be put back: {}",
            hwstamp(name, *before)
        )),
    }
}

/// One version's answer: what the filter promises, and what was heard.
fn takes_words(version: &str, takes: Option<Takes>, heard: Heard) -> String {
    let Heard { heard, stamped } = heard;
    if heard > 0 && stamped == heard {
        return format!("PTP {version}: yes ({heard} heard, all stamped)");
    }
    if heard >= PASSED_OVER && stamped == 0 {
        return format!("PTP {version}: NO ({heard} heard, none stamped)");
    }
    let seen = if heard > 0 {
        format!(" ({stamped} of {heard} heard were stamped)")
    } else {
        String::new()
    };
    let answer = match takes {
        Some(Takes::Yes) => "yes",
        Some(Takes::No) => "no",
        Some(Takes::NotStated) => "the driver does not say",
        None => "not known",
    };
    format!("PTP {version}: {answer}{seen}")
}

fn sends_words(sends: Sends) -> String {
    let mut words = format!("{} sent, ", sends.sent);
    let missing = sends.missing();
    if missing == 0 {
        words += "every stamp came";
    } else if sends.came == 0 {
        words += "NO stamp came";
    } else {
        let _ = write!(words, "{missing} stamps did not come within 1 s");
    }
    if let Some(slowest) = sends.slowest {
        let _ = write!(words, ", the slowest after {}", ms(slowest));
    }
    if sends.late > 0 {
        let _ = write!(
            words,
            ", {} later than the {} ms a clock here waits",
            sends.late,
            check::LATE_AFTER.as_millis()
        );
    }
    words
}

fn json_errno(value: Result<String, Option<i32>>) -> String {
    match value {
        Ok(value) => value,
        Err(Some(errno)) => format!("{{\"error\":{errno}}}"),
        Err(None) => "{\"error\":null}".into(),
    }
}

fn json_option(value: Option<&str>) -> String {
    value.map_or("null".into(), json_string)
}

/// The facts for scripts, as one JSON object.
fn data(
    card: &CardReport,
    versions: Option<(Takes, Takes)>,
    arrivals: Arrivals,
    rights: &[&str],
    live: &Live,
) -> String {
    let takes = |t: Option<Takes>| match t {
        Some(Takes::Yes) => "\"yes\"",
        Some(Takes::No) => "\"no\"",
        Some(Takes::NotStated) => "\"not-stated\"",
        None => "null",
    };
    let heard = |h: Heard| format!("{{\"heard\":{},\"stamped\":{}}}", h.heard, h.stamped);
    let phc = card.capabilities.ok().and_then(|c| c.phc_index);
    let rights: Vec<String> = rights.iter().map(|r| json_string(r)).collect();
    let mut out = format!(
        "{{\"driver\":{},\"kernel\":{},\"stamps_sent\":{},\"stamps_received\":{},\"clock\":{},\
         \"setting\":{},\"ptp_program\":\"{}\",\"missing_rights\":[{}],\
         \"ptp_2_0\":{{\"filter\":{},\"arrivals\":{}}},\"ptp_2_1\":{{\"filter\":{},\"arrivals\":{}}}",
        json_option(card.driver.as_deref()),
        json_option(card.kernel.as_deref()),
        card.stamps_sent(),
        card.stamps_received(),
        json_option(phc.map(|n| format!("/dev/ptp{n}")).as_deref()),
        json_errno(card.setting.map(|s| format!(
            "{{\"tx_type\":{},\"rx_filter\":{}}}",
            s.tx_type, s.rx_filter
        ))),
        match card.ptp_program {
            PtpProgram::NoneSeen => "none",
            PtpProgram::CardUnknown => "card-unknown",
            PtpProgram::OnThisCard => "on-this-card",
        },
        rights.join(","),
        takes(versions.map(|v| v.0)),
        heard(arrivals.v2_0),
        takes(versions.map(|v| v.1)),
        heard(arrivals.v2_1),
    );
    let sends = |s: Sends| {
        format!(
            "{{\"sent\":{},\"came\":{},\"late\":{},\"missing\":{},\"slowest_us\":{}}}",
            s.sent,
            s.came,
            s.late,
            s.missing(),
            s.slowest
                .map_or("null".into(), |t| t.as_micros().to_string())
        )
    };
    let _ = match live {
        Live::NotAsked => write!(out, ",\"stamp_test\":null}}"),
        Live::NotMade(why) => write!(
            out,
            ",\"stamp_test\":{{\"made\":false,\"why\":{}}}}}",
            json_string(why)
        ),
        Live::Made(domain, live) => write!(
            out,
            ",\"stamp_test\":{{\"made\":true,\"domain\":{domain},\"ptp_2_0\":{},\"ptp_2_1\":{},\
             \"setting_after\":\"{}\"}}}}",
            sends(live.v2_0),
            sends(live.v2_1),
            match live.restored {
                Restored::Untouched => "untouched",
                Restored::PutBack => "put-back",
                Restored::LeftToAnother => "left-to-another",
                Restored::Failed(_) => "failed",
            }
        ),
    };
    out
}

/// The check for a card that does not stamp both ways with a clock of its
/// own, or of which nothing is known.
fn cannot(around: &Around<'_>, card: &CardReport, made_of: &str) -> Check {
    let name = around.name;
    let virtual_card = card
        .driver
        .as_deref()
        .is_some_and(|d| VIRTUAL_DRIVERS.contains(&d));
    if let Err(errno) = card.capabilities {
        return Check::new(
            "stamps",
            Status::Skip,
            format!(
                "not known: {} ({made_of})",
                Refusal::NoCapabilities(errno).explain()
            ),
        );
    }
    if around.link == LinkKind::Wireless {
        return Check::new(
            "stamps",
            Status::Skip,
            format!(
                "{name} is Wi-Fi, and its driver offers no PTP stamps ({made_of}): Anyway \
                 stamps in software"
            ),
        );
    }
    if virtual_card || around.link != LinkKind::Wired {
        return Check::new(
            "stamps",
            Status::Skip,
            format!(
                "{name} is a virtual link ({made_of}) without PTP stamps; what a real card under \
                 it can do is not visible from here. Anyway stamps in software"
            ),
        );
    }
    let ways = match (card.stamps_sent(), card.stamps_received()) {
        (true, true) => "stamps PTP packets, but has no clock to be read",
        (true, false) => "stamps PTP packets going out, but not coming in",
        (false, true) => "stamps PTP packets coming in, but not going out",
        (false, false) => "cannot stamp PTP packets",
    };
    let clock = match card.clock {
        Some(_) => "it has a clock of its own",
        None => "it has no clock of its own",
    };
    Check::new(
        "stamps",
        Status::Ok,
        format!("{name} {ways} ({made_of}); {clock}. Anyway stamps in software"),
    )
}

/// The `stamps` check.
pub(crate) fn check(
    around: &Around<'_>,
    card: std::io::Result<&CardReport>,
    arrivals: Arrivals,
    live: &Live,
) -> Check {
    let card = match card {
        Ok(card) => card,
        Err(error) => {
            let why = match around.os {
                "macos" => "macOS does not say whether a network card can stamp PTP packets".into(),
                "windows" => {
                    "Anyway does not ask Windows whether a card can stamp PTP packets".into()
                }
                "linux" => format!("the card could not be asked ({error})"),
                os => format!("not asked on {os}"),
            };
            let mut check = Check::new(
                "stamps",
                Status::Skip,
                format!("not known: {why}. Anyway stamps in software here"),
            );
            if !matches!(live, Live::NotAsked) {
                check = check.detail("stamp test not made: there are no card's stamps to test");
            }
            return check;
        }
    };
    let name = around.name;
    let made_of = format!(
        "driver {}, Linux {}",
        card.driver.as_deref().unwrap_or("unknown"),
        card.kernel.as_deref().unwrap_or("unknown")
    );
    let arrivals = match live {
        Live::Made(_, live) => arrivals.and(live.arrivals.unwrap_or_default()),
        _ => arrivals,
    };
    let plan = card.plan();
    let filter = match live {
        Live::Made(_, live) => Some(live.rx_filter),
        _ => plan.ok().map(|plan| plan.rx_filter),
    };
    let versions = filter.map(check::filter_versions);

    // The rights the clock would need and this program lacks.
    let mut rights: Vec<&str> = Vec::new();
    let mut fixes: Vec<String> = Vec::new();
    if plan.is_ok_and(|plan| plan.set.is_some()) && !around.may_set {
        rights.push("cap_net_admin");
        fixes.push(format!(
            "{} (all at once: a second setcap replaces the first)",
            around.setcap
        ));
    }
    let phc = card.capabilities.ok().and_then(|c| c.phc_index);
    // EACCES and EPERM: a right. Any other error is no right missing.
    if let (Some(phc), Some(Err(Some(1 | 13)))) = (phc, card.clock) {
        rights.push("read the card's clock");
        fixes.push(format!(
            "sudo chmod a+r /dev/ptp{phc} (until the next restart; see TROUBLESHOOTING.md for good)"
        ));
    }
    let data = data(card, versions, arrivals, &rights, live);
    let live_line = match live {
        Live::NotAsked => None,
        Live::NotMade(why) => Some(format!("stamp test NOT made: {why}")),
        Live::Made(domain, live) => {
            let both = live.v2_0.and(live.v2_1);
            // By version only where they differ.
            let differ = (live.v2_0.missing() == 0) != (live.v2_1.missing() == 0);
            let words = if differ {
                format!(
                    "PTP 2.0: {}; PTP 2.1: {}",
                    sends_words(live.v2_0),
                    sends_words(live.v2_1)
                )
            } else {
                sends_words(both)
            };
            let after = restored_words(name, &live.restored)
                .unwrap_or_else(|| "the card's setting is as it was".into());
            Some(format!("stamp test, domain {domain}: {words}; {after}"))
        }
    };

    if !card.capabilities.is_ok_and(|caps| caps.hardware()) {
        let mut check = cannot(around, card, &made_of);
        check.details.extend(live_line);
        check.data = Some(data);
        return check;
    }

    let clock = phc.map(|n| format!("/dev/ptp{n}")).unwrap_or_default();
    let mut check = Check::new(
        "stamps",
        Status::Ok,
        format!(
            "{name} stamps PTP packets going out and coming in, with a clock of its own \
             ({clock}, {made_of})"
        ),
    );
    let setting = match (card.setting, card.set_on(), card.ptp_program) {
        (Err(_), ..) => "its setting cannot be read, so Anyway leaves it and stamps in software",
        (_, Some(_), PtpProgram::OnThisCard) => "a PTP program on this card holds its setting",
        (_, Some(_), PtpProgram::CardUnknown) => {
            "its setting is on, and a PTP program runs, on this card or another"
        }
        (_, Some(_), PtpProgram::NoneSeen) => {
            "its setting is on, though no PTP program is seen (ptp4l leaves it on when it ends)"
        }
        (_, None, PtpProgram::OnThisCard) => {
            "its setting is off, and a PTP program on this card does without it"
        }
        (_, None, _) => "no program holds its setting, which is off",
    };
    check.details.push(format!(
        "{}; {}; {setting}",
        takes_words("2.0", versions.map(|v| v.0), arrivals.v2_0),
        takes_words("2.1", versions.map(|v| v.1), arrivals.v2_1),
    ));
    if !rights.is_empty() {
        check.details.push(format!(
            "this program lacks a right ({}), so Anyway stamps in software",
            rights.join(", ")
        ));
    } else if let Some(Err(errno)) = card.clock {
        check.status = Status::Warn;
        check
            .details
            .push(Refusal::ClockUnreadable(errno).explain());
    }
    check.details.extend(live_line);

    match plan {
        Err(why @ Refusal::SetByAnotherProgram(_)) => {
            check.status = Status::Warn;
            check.details.push(why.explain());
            fixes.push(format!(
                "stop that program if it is not wanted, then: sudo hwstamp_ctl -i {name} -t 0 -r 0"
            ));
        }
        Err(why @ Refusal::NoFilter) => check.details.push(why.explain()),
        _ => {}
    }
    let passed_over = |h: Heard| h.heard >= PASSED_OVER && h.stamped == 0;
    if passed_over(arrivals.v2_1) && !passed_over(arrivals.v2_0) {
        check.status = Status::Warn;
        fixes.push(
            if card.can_stamp_every_packet() && filter != Some(FILTER_ALL) {
                format!(
                "let the card stamp every packet: sudo hwstamp_ctl -i {name} -t 1 -r 1; or have \
                 the leader send PTP 2.0"
            )
            } else {
                "have the leader send PTP 2.0, or stamp in software: --ptp-hardware-timestamps off"
                    .into()
            },
        );
    } else if passed_over(arrivals.v2_0)
        || arrivals.v2_0.heard - arrivals.v2_0.stamped >= PASSED_OVER
        || arrivals.v2_1.heard - arrivals.v2_1.stamped >= PASSED_OVER
    {
        check.status = Status::Warn;
        fixes.push(DRIVER_FIX.into());
    }
    if let Live::Made(_, live) = live {
        let both = live.v2_0.and(live.v2_1);
        if both.sent > 0 && both.came == 0 {
            check.status = Status::Fail;
            fixes.push(DRIVER_FIX.into());
        } else if live.v2_1.came == 0 && live.v2_1.sent > 0 && live.v2_0.missing() == 0 {
            check.status = check.status.max(Status::Warn);
            fixes.push("send PTP 2.0 here: --ptp-minor-version 0".into());
        } else if both.missing() > 0 || both.late > 0 {
            check.status = check.status.max(Status::Warn);
            fixes.push(DRIVER_FIX.into());
        }
        if matches!(live.restored, Restored::Failed(_)) {
            check.status = check.status.max(Status::Warn);
        }
    }
    fixes.dedup();
    if !fixes.is_empty() {
        check.fix = Some(fixes.join("; and "));
    }
    check.data = Some(data);
    check
}

const DRIVER_FIX: &str = "this is the card's driver, not the network: try a newer kernel, or \
                          stamp in software: --ptp-hardware-timestamps off";

/// Makes the live test, or says why not. `in_use`: the domains heard, or
/// why none could be.
pub(crate) fn run(
    interface: Ipv4Addr,
    name: &str,
    may_set: bool,
    in_use: Result<BTreeSet<u8>, String>,
) -> Live {
    let card = match check::inspect(interface) {
        Ok(card) => card,
        Err(error) => return Live::NotMade(error.to_string()),
    };
    if let Err(why) = card.plan() {
        return Live::NotMade(why.explain());
    }
    if card.ptp_program != PtpProgram::NoneSeen {
        return Live::NotMade(refusal_words(
            name,
            &LiveRefusal::PtpProgram(card.ptp_program),
        ));
    }
    if card.link_up == Some(false) {
        return Live::NotMade(refusal_words(name, &LiveRefusal::NoLink));
    }
    if let Some(Err(errno)) = card.clock {
        return Live::NotMade(Refusal::ClockUnreadable(errno).explain());
    }
    if card.plan().is_ok_and(|plan| plan.set.is_some()) && !may_set {
        return Live::NotMade("this program may not set the card (cap_net_admin)".into());
    }
    let domain = match in_use.map(|in_use| free_domain(&in_use)) {
        Ok(Some(domain)) => domain,
        Ok(None) => return Live::NotMade("no PTP domain is free".into()),
        Err(why) => {
            return Live::NotMade(format!(
                "PTP could not be heard, so no domain is known to be free ({why})"
            ))
        }
    };
    if crate::stopped() {
        return Live::NotMade("stopped".into());
    }
    eprintln!("{}", notice(&card, domain));
    match check::live(interface, domain, &crate::stopped) {
        Ok(report) => Live::Made(domain, report),
        Err(refusal) => Live::NotMade(refusal_words(name, &refusal)),
    }
}

#[cfg(test)]
mod tests;
