// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream::describe_server::protocol`: a request head read and
//! answered, as the describe server does (`send --serve-sdp`).

#![no_main]

use anyway_stream::describe_server::protocol::{
    answer, parse_head, refusal, HostRule, Lookup, MAX_HEAD, MAX_HEADERS,
};
use libfuzzer_sys::fuzz_target;

const SDP: &[u8] = b"v=0\r\no=- 77 1 IN IP4 192.0.2.1\r\ns=A\r\nt=0 0\r\n";

/// Serves one description, under id 77 and the name "A".
struct One;

impl Lookup for One {
    fn by_id(&self, id: u64) -> Option<Vec<u8>> {
        (id == 77).then(|| SDP.to_vec())
    }
    fn by_name(&self, escaped: &str) -> Option<Vec<u8>> {
        (escaped == "A").then(|| SDP.to_vec())
    }
}

fuzz_target!(|data: &[u8]| {
    let hosts = HostRule {
        names: vec!["*.test".to_string(), "desk.example".to_string()],
    };
    let mut rest = data;
    // Requests one after another, as on one RTSP connection.
    for _ in 0..16 {
        match parse_head(rest) {
            Ok(Some((request, used))) => {
                assert!(used <= rest.len() && used <= MAX_HEAD);
                assert!(request.headers.len() <= MAX_HEADERS);
                let reply = answer(&request, &hosts, &One);
                assert!(reply.bytes.len() <= 1024 + SDP.len() + 2 * MAX_HEAD);
                rest = &rest[used..];
            }
            Ok(None) => {
                assert!(rest.len() < MAX_HEAD);
                return;
            }
            Err(bad) => {
                let reply = refusal(bad);
                assert!(reply.close);
                return;
            }
        }
    }
});
