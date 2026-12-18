// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream_proto::rtsp::Response::parse`.

#![no_main]

use anyway_stream_proto::rtsp::Response;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(Some((response, used))) = Response::parse(data) else {
        return;
    };
    // It never claims more bytes than there are, and the body is held in them.
    assert!(used <= data.len());
    assert!(response.body.len() <= used);
    let _ = response.header("content-type");
    // The next response of a stream starts where this one ended.
    let _ = Response::parse(&data[used..]);
});
