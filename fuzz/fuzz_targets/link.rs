// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a link takes from its port: `wire::Message::read` with a round trip
//! through `write`, `rtcp::read_nacks`, and both ends of
//! `anyway_link_core::session::Link`, given any datagrams at any times from
//! an allowed address.

#![no_main]

use anyway_link_core::rtcp;
use anyway_link_core::session::Link;
use anyway_link_core::wire::{classify, Datagram, Description, Message, HELLO_BYTES, MAX_BYTES};
use libfuzzer_sys::fuzz_target;
use std::net::SocketAddr;

fuzz_target!(|data: &[u8]| {
    if let Some(message) = Message::read(data) {
        assert_eq!(classify(data), Datagram::Link);
        let mut out = [0; MAX_BYTES];
        let length = message.write(&mut out);
        assert_eq!(Message::read(&out[..length]), Some(message));
    }
    let mut asked = 0;
    rtcp::read_nacks(data, 1, 2, |_| asked += 1);
    assert!(asked <= data.len() / 4 * 17);

    // The same bytes as datagrams of a given length, a given time apart.
    let Some((&[length, apart, from], mut rest)) = data.split_first_chunk::<3>() else {
        return;
    };
    let far: SocketAddr = ([127, 0, 0, 1], 5010).into();
    let other: SocketAddr = ([127, 0, 0, 1], 5011).into();
    let mut number = 0;
    let mut random = || {
        number += 1;
        number
    };
    let ours = Description::default;
    let mut ends = [
        Link::call(far, ours(), 8, &mut random).unwrap(),
        Link::listen(&[far.ip()], ours(), 8, &mut random).unwrap(),
    ];
    let mut now = 0;
    let mut out = [0; MAX_BYTES];
    while !rest.is_empty() {
        let (datagram, later) = rest.split_at(rest.len().min(length as usize + 1));
        rest = later;
        now += i64::from(apart) * 10_000_000;
        // Padded to a hello's length, or few would be one.
        let mut whole = datagram.to_vec();
        whole.resize(datagram.len().max(HELLO_BYTES), 0);
        let source = if from & 1 == 0 { far } else { other };
        for end in &mut ends {
            end.receive(now, source, &whole, &mut random);
            end.tick(now, &mut random);
            let mut sent = 0;
            while let Some((length, _)) = end.poll(now, &mut out, &mut random) {
                assert!(length <= HELLO_BYTES);
                sent += 1;
                assert!(sent <= 3, "it never answers one datagram with many");
            }
        }
    }
});
