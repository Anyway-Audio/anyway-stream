// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Runs the bridge on the Linux PipeWire card ([`PwCard`]), for the bench.
//!
//!     linux_bridge --interface ADDR --domain N --feed NAME [--send NAME]
//!                  [--match] [--force-shared-rate] [--seconds N]
//!                  [--resize-at SECS IN OUT] [--remake-at SECS]
//!
//! Makes the card ("Paradiso bridge", 2 in and 2 out) in PipeWire, starts
//! the bridge on PTP on the domain (no default: a bench uses a private
//! one), finds the stream `NAME` and puts it on inputs 1-2, and with
//! `--send` sends outputs 1-2 as a stream of that name. Under `--match`
//! the card moves to the first stream's rate if PipeWire allows it
//! which makes its nodes again. `--resize-at` resizes the card to IN
//! inputs and OUT outputs SECS seconds in (`Bridge::set_channels`: the
//! bridge attaches the card again); `--remake-at` makes the card's nodes
//! again SECS seconds in, with the bridge parked meanwhile
//! (`PwCardHooks::ask_remake`, as after a force the graph did not take:
//! made again without a force, so under `--match` the match goes; it
//! needs no `--match`). Prints every event the bridge tells, and once
//! a second the card's rate, the moves, remakes and refusals, the cycles
//! the card's thread started itself (`fallback`), the input frames
//! programs were handed before the bridge wrote them (`input missing`)
//! and each feed's state; the counts again at the end. Stops after
//! `--seconds` (60 by default). Linux with the crate's `pipewire` and
//! `test-support` features (`--features pipewire,test-support`); it uses
//! the real PipeWire graph and the network, so it is a bench tool: see
//! `docs/linux-sound-card.md`.

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
fn main() {
    eprintln!("linux_bridge needs Linux and the `pipewire` feature");
    std::process::exit(2);
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
fn main() {
    if let Err(error) = linux::run() {
        eprintln!("linux_bridge: {error}");
        std::process::exit(1);
    }
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod linux {
    use std::net::Ipv4Addr;
    use std::time::{Duration, Instant};

    use paradiso_card_bridge::pipewire::{PwCard, PwCardConfig, MATCH_DISCONNECTS};
    use paradiso_card_bridge::{
        Bridge, BridgeConfig, Browser, Capacity, ClockPolicy, Event, FeedSpec, Lookup, Owned,
        RateMismatch, SendSpec,
    };

    struct Args {
        interface: Ipv4Addr,
        domain: u8,
        feed: String,
        send: Option<String>,
        matched: bool,
        force_shared_rate: bool,
        seconds: u64,
        resize_at: Option<(f64, u32, u32)>,
        remake_at: Option<f64>,
    }

    fn args() -> Result<Args, String> {
        let mut interface = None;
        let mut domain = None;
        let mut feed = None;
        let mut send = None;
        let mut matched = false;
        let mut force_shared_rate = false;
        let mut seconds = 60;
        let mut resize_at = None;
        let mut remake_at = None;
        let mut given = std::env::args().skip(1);
        while let Some(arg) = given.next() {
            let mut value = || given.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--interface" => {
                    interface = Some(value()?.parse().map_err(|_| "--interface: an address")?)
                }
                "--domain" => domain = Some(value()?.parse().map_err(|_| "--domain: 0 to 127")?),
                "--feed" => feed = Some(value()?),
                "--send" => send = Some(value()?),
                "--match" => matched = true,
                "--force-shared-rate" => force_shared_rate = true,
                "--seconds" => seconds = value()?.parse().map_err(|_| "--seconds: a number")?,
                "--resize-at" => {
                    let at = value()?.parse().map_err(|_| "--resize-at: seconds")?;
                    let inputs = value()?.parse().map_err(|_| "--resize-at: inputs")?;
                    let outputs = value()?.parse().map_err(|_| "--resize-at: outputs")?;
                    resize_at = Some((at, inputs, outputs));
                }
                "--remake-at" => {
                    remake_at = Some(value()?.parse().map_err(|_| "--remake-at: seconds")?)
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(Args {
            interface: interface.ok_or("--interface is needed")?,
            domain: domain.ok_or("--domain is needed (use a private one)")?,
            feed: feed.ok_or("--feed is needed")?,
            send,
            matched,
            force_shared_rate,
            seconds,
            resize_at,
            remake_at,
        })
    }

    pub fn run() -> Result<(), String> {
        let args = args()?;
        let mut config = PwCardConfig::default();
        config.force_shared_rate = args.force_shared_rate;
        let card = PwCard::new(config).map_err(|error| error.to_string())?;
        let hooks = card.hooks();
        let owned = Owned::new(card);
        let mut bridge_config = BridgeConfig::new(
            args.interface,
            ClockPolicy::ptp(None),
            Capacity::new(2, 2).map_err(|error| error.to_string())?,
        );
        bridge_config.domain = args.domain;
        if args.matched {
            bridge_config.rate_mismatch = RateMismatch::Match;
            println!("{MATCH_DISCONNECTS}");
        }
        let bridge: Bridge<PwCard> = owned
            .start(bridge_config)
            .map_err(|error| error.to_string())?;
        if let Some(name) = &args.send {
            bridge
                .add_send(SendSpec::new(name.clone(), vec![0, 1]))
                .map_err(|error| error.to_string())?;
        }
        let feed = bridge
            .add_feed(FeedSpec::new(args.feed.clone(), vec![Some(0), Some(1)]))
            .map_err(|error| error.to_string())?;
        let mut browser =
            Browser::start(args.interface, &Lookup::Multicast).map_err(|e| e.to_string())?;
        let mut heard = Vec::new();
        let mut described = false;
        let start = Instant::now();
        let mut next_status = Duration::from_secs(1);
        let mut resize_at = args.resize_at;
        let mut remake_at = args.remake_at;
        let counts = |bridge: &Bridge<PwCard>| {
            let state = bridge.state();
            format!(
                "rate {} Hz, moves {}, remakes {}, refusals {}, not driving {}, fallback {}, \
                 input missing {}",
                bridge.format().rate(),
                state.rerates,
                state.remakes,
                state.match_refusals,
                state.not_driving,
                hooks.fallback_cycles(),
                state.input_missing
            )
        };
        while start.elapsed() < Duration::from_secs(args.seconds) {
            let now = start.elapsed().as_secs_f64();
            if let Some((_, inputs, outputs)) = resize_at.filter(|&(at, ..)| now >= at) {
                resize_at = None;
                println!("{now:7.3} s resizing to {inputs} in, {outputs} out");
                if let Err(error) = bridge.set_channels(inputs, outputs) {
                    println!("{now:7.3} s resize refused: {error}");
                }
            }
            if remake_at.is_some_and(|at| now >= at) {
                remake_at = None;
                println!("{now:7.3} s asking for a remake");
                hooks.ask_remake();
            }
            browser
                .poll(&mut heard)
                .map_err(|error| error.to_string())?;
            heard.clear();
            if !described {
                if let Some(found) = browser.find(&args.feed) {
                    bridge
                        .describe_feed(feed, Some(found))
                        .map_err(|error| error.to_string())?;
                    described = true;
                }
            }
            for event in bridge.events() {
                println!("{:7.3} s {event:?}", start.elapsed().as_secs_f64());
                if let Event::Stopped(_) = event {
                    return Err("the bridge stopped".into());
                }
            }
            if start.elapsed() >= next_status {
                next_status += Duration::from_secs(1);
                println!(
                    "{:7.3} s {}, feeds {:?}",
                    start.elapsed().as_secs_f64(),
                    counts(&bridge),
                    bridge.state().feeds
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        println!("at the end: {}", counts(&bridge));
        bridge.stop().map_err(|error| error.to_string())
    }
}
