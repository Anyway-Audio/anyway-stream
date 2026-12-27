// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Several unicast streams of one program to one machine, on ports 5004,
//! 5006 and so on, each stopped when its receiver is gone. For
//! `scripts/keepalive-lab.py`.
//!
//! unicast_sends FROM TO COUNT DIRECTORY: writes DIRECTORY/N.sdp for each.

use std::error::Error;
use std::net::Ipv4Addr;

use anyway_stream::clock::ClockModel;
use anyway_stream::keepalive::KeepAlive;
use anyway_stream::net;
use anyway_stream::send_session::{SendConfig, SendSession, Tone};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut next = || args.next().ok_or("unicast_sends FROM TO COUNT DIRECTORY");
    let (from, to): (Ipv4Addr, Ipv4Addr) = (next()?.parse()?, next()?.parse()?);
    let (count, directory): (u16, String) = (next()?.parse()?, next()?);
    let mut threads = Vec::new();
    for n in 0..count {
        let mut config = SendConfig::new(format!("stream {n}"), 2);
        config.destination = Some(to);
        config.port = 5004 + 2 * n;
        config.keep_alive = KeepAlive::Stop;
        let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
        let mut session = SendSession::open(from, config, None, model)?;
        std::fs::write(format!("{directory}/{n}.sdp"), session.description())?;
        threads.push(std::thread::spawn(move || {
            let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
            let mut said = None;
            while let Some(reader) = session.keep_alive(0) {
                session.send_next(&mut tone);
                let status = reader.status();
                if said.replace(status.state) != Some(status.state) {
                    println!("{n}: {}", status.describe(to));
                }
            }
        }));
    }
    for thread in threads {
        let _ = thread.join();
    }
    Ok(())
}
