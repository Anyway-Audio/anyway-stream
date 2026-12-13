// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso_proto::dns` is `paradiso_dns::wire`, moved: the same items
//! under the old path, behaving as they did.

use paradiso_proto::dns;

/// A value made through one path is accepted where the other path's type
/// is asked for, which only the same type allows.
#[test]
fn reexport_is_same_type() {
    fn takes_new(message: paradiso_dns::wire::Message) -> paradiso_dns::wire::Message {
        message
    }
    let old: dns::Message =
        dns::Message::query(&[(&dns::Name::new("_rtsp._tcp.local"), dns::TYPE_PTR)]);
    let back: dns::Message = takes_new(old.clone());
    assert_eq!(back, old);
    let _: paradiso_dns::wire::Name = dns::Name::new("desk.local");
    let _: paradiso_dns::wire::DnsError = dns::DnsError::Truncated;
    assert_eq!(
        core::any::TypeId::of::<dns::Record>(),
        core::any::TypeId::of::<paradiso_dns::wire::Record>()
    );
    assert_eq!(dns::MULTICAST, paradiso_dns::wire::MULTICAST);
    assert_eq!((dns::PORT, dns::SERVER_PORT), (5353, 53));
}

/// Two of the module's own tests, run again through the old path.
#[test]
fn old_dns_tests_pass_moved() {
    let name = dns::Name::new("_rtsp._tcp.local");
    let bytes = dns::Message::query(&[(&name, dns::TYPE_PTR)])
        .write()
        .unwrap();
    assert_eq!(
        bytes,
        [
            &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0][..],
            b"\x05_rtsp\x04_tcp\x05local\x00",
            &[0, 12, 0, 1],
        ]
        .concat()
    );
    let parsed = dns::Message::parse(&bytes).unwrap();
    assert!(!parsed.response && !parsed.questions[0].unicast_response);

    let mut looping = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    looping.extend_from_slice(&[0xc0, 12, 0, 12, 0, 1]);
    assert_eq!(dns::Message::parse(&looping), Err(dns::DnsError::BadName));
}
