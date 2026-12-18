// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Code written against the old names builds and gives the new crates'
//! own types and values.

fn same_type<T>(_: &T, _: &T) {}

#[test]
fn dns_through_the_shim_is_the_new_crate() {
    let old = paradiso_dns::Name::new("_ravenna._tcp.local").unwrap();
    let new = anyway_dns::Name::new("_ravenna._tcp.local").unwrap();
    same_type(&old, &new);
    assert_eq!(old, new);
    assert_eq!(paradiso_dns::PORT, anyway_dns::PORT);
    // The `std` feature was forwarded: the socket driver module exists.
    let _ = std::any::type_name::<paradiso_dns::driver::Mdns>();
}

#[test]
fn proto_modules_and_constants() {
    assert_eq!(paradiso_proto::rtp::HEADER_LEN, 12);
    // The proto crate's own re-export of dns is the same module as the shim's.
    assert_eq!(paradiso_proto::dns::PORT, paradiso_dns::PORT);
}

#[test]
fn stream_types_are_the_new_ones() {
    assert_eq!(paradiso::net::DSCP_MEDIA, anyway_stream::net::DSCP_MEDIA);
    assert_eq!(paradiso::net::DSCP_CLOCK, 46);
    // A type crossing the old/new boundary: the bridge's browser is the stream's.
    fn takes_new(_: Option<anyway_stream::browse::Lookup>) {}
    let none: Option<paradiso::browse::Lookup> = None;
    takes_new(none);
    let _: Option<paradiso_card_bridge::Browser> = None;
    let _: Option<anyway_card_bridge::Browser> = None;
}

#[test]
fn bridge_and_audio() {
    let old = paradiso_card_bridge::CardFormat::new(48_000, 1000);
    let new = anyway_card_bridge::CardFormat::new(48_000, 1000);
    assert_eq!(old.is_ok(), new.is_ok());
    assert_eq!(paradiso_audio::MAX_FEEDS, 64);
}

#[test]
fn card_layout() {
    assert_eq!(paradiso_card_layout::names::MAX_NAME_BYTES, 63);
}
