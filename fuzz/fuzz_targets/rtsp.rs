// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso_proto::rtsp::Response::parse`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso_proto::rtsp::Response;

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
