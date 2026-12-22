// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The spec grammar of design 1.1: parse, print, and refusals.

use anyway_conformance::{Level, ParseErrorKind, Spec, Standard, id};

#[test]
fn the_design_examples_parse() {
    for text in [
        "anyway",
        "strict",
        "strict,ptp.serve-hold=on",
        "anyway,aes67=strict",
        "strict,st2059-2=anyway",
    ] {
        let spec = Spec::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(spec.to_string(), text, "prints as written");
    }
}

#[test]
fn items_are_read() {
    let spec = Spec::parse("strict,aes67=anyway,ptp.serve-hold=on,aes67.priority1=off").unwrap();
    assert_eq!(spec.global(), Some(Level::Strict));
    assert_eq!(spec.standard(Standard::Aes67), Some(Level::Anyway));
    assert_eq!(spec.standard(Standard::Ptp), None);
    assert_eq!(spec.departure(id("ptp.serve-hold")), Some(true));
    assert_eq!(spec.departure(id("aes67.priority1")), Some(false));
    assert_eq!(spec.departure(id("ptp.two-worse-announces")), None);
}

#[test]
fn printing_is_canonical() {
    // Standards first, in key order, then departures in registry order.
    let spec = Spec::parse("strict,ptp.serve-hold=on,aes67.priority1=off,sap=anyway,aes67=anyway")
        .unwrap();
    assert_eq!(
        spec.to_string(),
        "strict,aes67=anyway,sap=anyway,aes67.priority1=off,ptp.serve-hold=on"
    );
}

#[test]
fn within_one_text_the_later_item_wins() {
    let spec = Spec::parse("anyway,aes67=strict,aes67=anyway,ptp.serve-hold=off,ptp.serve-hold=on")
        .unwrap();
    assert_eq!(spec.standard(Standard::Aes67), Some(Level::Anyway));
    assert_eq!(spec.departure(id("ptp.serve-hold")), Some(true));
}

#[test]
fn spaces_around_items_are_allowed() {
    let spec = Spec::parse(" strict , ptp.serve-hold=on ").unwrap();
    assert_eq!(spec.to_string(), "strict,ptp.serve-hold=on");
}

fn kind(text: &str) -> ParseErrorKind {
    Spec::parse(text).unwrap_err().kind
}

#[test]
fn refusals() {
    assert_eq!(kind(""), ParseErrorKind::Empty);
    assert_eq!(kind("aes67=strict"), ParseErrorKind::NoGlobal);
    assert_eq!(kind("strict,anyway"), ParseErrorKind::GlobalTwice);
    assert_eq!(kind("strict,,aes67=strict"), ParseErrorKind::EmptyItem);
    assert_eq!(kind("strict,aes67"), ParseErrorKind::NoValue);
    assert_eq!(kind("strict,aes68=strict"), ParseErrorKind::UnknownStandard);
    assert_eq!(
        kind("strict,aes67.priorty1=on"),
        ParseErrorKind::UnknownDeparture
    );
    assert_eq!(kind("strict,aes67=on"), ParseErrorKind::NotALevel);
    assert_eq!(
        kind("strict,aes67.priority1=strict"),
        ParseErrorKind::NotOnOff
    );
    assert_eq!(
        kind("strict,ptp-2008=strict"),
        ParseErrorKind::StrictNotOffered
    );
    assert_eq!(kind("strict,aes70.authority=on"), ParseErrorKind::AChoice);
    assert_eq!(kind("Strict"), ParseErrorKind::NoGlobal);
}

#[test]
fn unknown_names_get_the_nearest() {
    let e = Spec::parse("strict,aes67.priorty1=on").unwrap_err();
    assert_eq!(e.nearest, Some("aes67.priority1"));
    assert_eq!(
        e.to_string(),
        "unknown departure 'aes67.priorty1' (did you mean aes67.priority1?)"
    );
    let e = Spec::parse("strict,st2059=strict").unwrap_err();
    assert_eq!(e.nearest, Some("st2059-2"));
    let e = Spec::parse("strict,zzzzzzzzzzzz=strict").unwrap_err();
    assert_eq!(e.nearest, None);
}

#[test]
fn an_older_edition_may_be_named_anyway() {
    let spec = Spec::parse("strict,ptp-2008=anyway").unwrap();
    assert_eq!(spec.standard(Standard::Ptp2008), Some(Level::Anyway));
}

#[test]
fn overrides_without_a_global_for_old_flags() {
    let spec = Spec::parse_overrides(
        "aes67.priority1=off,aes67.announce-interval=off,aes67.announce-timeout=off,\
         ptp.foreign-window-floor=off",
    )
    .unwrap();
    assert_eq!(spec.global(), None);
    assert_eq!(spec.departure(id("aes67.announce-timeout")), Some(false));
    assert_eq!(
        Spec::parse_overrides("strict").unwrap_err().kind,
        ParseErrorKind::GlobalNotAllowed
    );
    assert_eq!(Spec::parse_overrides("").unwrap().to_string(), "");
}

/// Review: spaces around `=` are taken, as around commas.
#[test]
fn spaces_around_the_equals_sign_are_taken() {
    let spec = Spec::parse("strict, ptp.serve-hold = on , aes67 =anyway").unwrap();
    assert_eq!(spec.to_string(), "strict,aes67=anyway,ptp.serve-hold=on");
}
