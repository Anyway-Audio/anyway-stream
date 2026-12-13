// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso card`: owns the Paradiso sound card on macOS and runs AES67
//! receives onto its inputs and sends from its outputs at once, with the
//! card following the network's clock.
//!
//! The bridge between the card and the network is the library's
//! (`paradiso_card_bridge::bridge::Bridge`); this is the command around it:
//! the mapping, the card's size, the browser that finds the streams, the
//! words, and the status line each second.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use paradiso::browse::Lookup;
use paradiso::net::local_now_ns;
use paradiso::proto::sdp::StreamInfo;
use paradiso::ptp_service::PtpOptions;
use paradiso_card::{AttachError, DEFAULT_INPUT_LEAD};

use crate::card_report::{clocking, noisy_sends_note, stopped_words, told_words, Named, Streams};
use crate::mapping::{self, Mapping};
use paradiso_card_bridge::bridge::Bridge;
use paradiso_card_bridge::main_thread::Told;
use paradiso_card_bridge::rt::{least_delay, Capacity};
use paradiso_card_bridge::rules::CardClock;
use paradiso_card_bridge::state::{BridgeConfig, BridgeError, Event, FeedSpec, SendSpec};

/// What the command was given.
pub struct CardArgs {
    pub file: Option<PathBuf>,
    pub receives: Vec<String>,
    pub sends: Vec<String>,
    pub inputs: Option<u32>,
    pub outputs: Option<u32>,
    pub free_run: bool,
    pub stream_clock: bool,
    pub hold_delay: bool,
    pub link_offset_ms: Option<f64>,
    pub seconds: Option<u64>,
}

/// What to say about a PTP service that could not start (`error`, from
/// the bridge's state): under --free-run it is done without, with a note to
/// print, since free running is the way out then; otherwise the command
/// stops with the error.
fn ptp_unless_free_run(error: Option<&str>, free_run: bool) -> Result<Option<String>, String> {
    match error {
        None => Ok(None),
        Some(error) if free_run => Ok(Some(format!(
            "PTP could not start ({error}); free-running without it: the card and the \
             sends stay on this Mac's clock."
        ))),
        Some(error) => Err(error.to_string()),
    }
}

/// What to say when `--link-offset-ms` asks for less than the Mac card's
/// least delay ([`least_delay`] of its input lead: 240 frames, 5 ms), which
/// receives are then read at.
fn link_offset_raised(ms: f64) -> Option<String> {
    let least = least_delay(DEFAULT_INPUT_LEAD as u32);
    let frames = (ms * 48.0).round() as u32;
    (frames < least).then(|| {
        format!(
            "--link-offset-ms {ms} is below the card's least delay: receives are read {} ms \
             ({least} frames) behind their timestamps.",
            least as f64 / 48.0
        )
    })
}

/// The name of process `pid`, as `ps` gives it (its last path part).
fn process_name(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text.trim().rsplit('/').next()?.to_string();
    (!name.is_empty()).then_some(name)
}

/// The words for a card another program (`pid`, named `name` if known)
/// owns; the Cielo engine is stopped with the Paradiso service.
fn owned_words(pid: u32, name: Option<&str>) -> String {
    let busy = AttachError::Busy { pid }.to_string();
    match name {
        Some("cielo") => format!("{busy} It is the Cielo engine: stop the Paradiso service first."),
        _ => busy,
    }
}

/// The command's words for the bridge refusing.
fn bridge_words(error: BridgeError) -> String {
    match error {
        BridgeError::NotInstalled => AttachError::NotInstalled.to_string(),
        BridgeError::Owned { pid } => owned_words(pid, process_name(pid).as_deref()),
        BridgeError::Card(text)
        | BridgeError::Ptp(text)
        | BridgeError::Send(text)
        | BridgeError::Spawn(text) => text,
        BridgeError::NoMaster => "no PTP master on this network; AES67 receivers need one. \
                                  Add --grandmaster to serve the clock from this machine, or \
                                  --free-run to send without one"
            .to_string(),
        other => other.to_string(),
    }
}

/// Reads and checks the mapping from the file and the flags.
fn read_mapping(args: &CardArgs) -> crate::Result<Mapping> {
    let mut mapping = match &args.file {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            mapping::from_toml(&text)?
        }
        None => Mapping::default(),
    };
    mapping.merge_flags(&args.receives, &args.sends, args.inputs, args.outputs)?;
    mapping.check()?;
    if let Some(ms) = args.link_offset_ms {
        if !(ms.is_finite() && (0.0..=1000.0).contains(&ms)) {
            return Err("--link-offset-ms takes 0 to 1000".into());
        }
        if let Some(note) = link_offset_raised(ms) {
            eprintln!("{note}");
        }
    }
    Ok(mapping)
}

pub fn run(
    interface: Ipv4Addr,
    options: PtpOptions,
    lookup: Lookup,
    args: CardArgs,
) -> crate::Result<()> {
    let mapping = read_mapping(&args)?;
    let mut owned = Bridge::own().map_err(bridge_words)?;
    // Sized as the mapping asks; the heartbeat is kept up by each call.
    let (inputs, outputs) = owned.channels();
    let want = mapping.card_size((inputs as u32, outputs as u32));
    if want != (inputs as u32, outputs as u32) {
        eprintln!(
            "Sizing the card to {} in, {} out (from {inputs} in, {outputs} out)...",
            want.0, want.1
        );
        owned.set_channels(want.0, want.1).map_err(bridge_words)?;
    }
    let (inputs, outputs) = owned.channels();
    eprintln!("Owning the Paradiso sound card: {inputs} in, {outputs} out.");
    if let Err(error) = owned
        .clear_names()
        .and_then(|()| owned.set_names(&mapping.input_names(), &mapping.output_names()))
    {
        eprintln!("Channel names not set: {}", bridge_words(error));
    }

    // The clock (see `clocking`).
    let clocked = clocking(
        args.free_run,
        args.stream_clock,
        !mapping.sends.is_empty(),
        options.grandmaster.then_some(options.priority1),
    );
    let config = BridgeConfig {
        interface,
        domain: options.domain,
        policy: clocked.policy,
        clock_id: options.identity.map(|identity| identity.0),
        capacity: Capacity {
            feeds: mapping.receives.len(),
            sends: mapping.sends.len(),
        },
        link_offset_ms: args.link_offset_ms,
        hold_delay: args.hold_delay,
        lock_wait_secs: clocked.lock_wait_secs,
        stream_timed_receives: clocked.stream_timed_receives,
    };
    // Said once, after the first look that found no lock; Ctrl-C gives the
    // wait up.
    let seconds = config.lock_wait_secs;
    let mut said = false;
    let started = owned.start_watching(config, || {
        if !said {
            eprintln!("PTP: waiting up to {seconds} s for a lock...");
            said = true;
        }
        !crate::stopped()
    });
    if crate::stopped() || started.as_ref().is_err_and(|e| *e == BridgeError::GaveUp) {
        return Ok(());
    }
    let bridge = started.map_err(bridge_words)?;
    let ptp_error = bridge.state().ptp_error;
    match ptp_unless_free_run(ptp_error.as_deref(), args.free_run) {
        Ok(Some(note)) => eprintln!("{note}"),
        Ok(None) => {}
        Err(error) => {
            let _ = bridge.stop();
            return Err(error.into());
        }
    }
    let ptp = bridge.ptp_status();
    let later = match ptp.is_some() {
        true => " until PTP locks",
        false => "",
    };
    match bridge.started_on() {
        CardClock::Ptp => {
            if let Some(status) = &ptp {
                eprintln!("{}", crate::ptp_line(status));
            }
        }
        CardClock::Waiting => {
            eprintln!("No PTP lock: the card follows the first stream's own clock{later}.")
        }
        CardClock::Mac => {
            eprintln!("Free-running: the card and the sends on this Mac's clock{later}.")
        }
        CardClock::Stream => {}
    }

    let result = bridge_run(&bridge, interface, &lookup, &mapping, &args);
    // The sends withdrawn, the streams left, the card released.
    match (bridge.stop(), result) {
        (Ok(()), Started::Ran(result)) => {
            eprintln!("Stopped: sends withdrawn, streams left, card released.");
            result
        }
        (Ok(()), Started::Refused(error)) => Err(error.into()),
        (Err(error), _) => Err(bridge_words(error).into()),
    }
}

/// How the run went: refused before it ran (a send that could not open,
/// say: nothing else is said), or ran, and how it ended.
enum Started {
    Refused(String),
    Ran(crate::Result<()>),
}

/// Adds the mapping's sends and receives to the bridge, then prints what
/// it tells and the status line each second until stopped.
fn bridge_run(
    bridge: &Bridge,
    interface: Ipv4Addr,
    lookup: &Lookup,
    mapping: &Mapping,
    args: &CardArgs,
) -> Started {
    let mut streams = Streams::default();
    for map in &mapping.sends {
        let spec = SendSpec {
            name: map.name.clone(),
            destination: map.destination,
            port: map.port.unwrap_or(5004),
            outputs: map.outputs(),
            session_id: None,
        };
        let id = match bridge.add_send(spec) {
            Ok(id) => id,
            Err(error) => return Started::Refused(bridge_words(error)),
        };
        if let Some(description) = bridge.send_description(id) {
            eprintln!("Sending {description} from outputs {}", map.channels);
        }
        streams
            .sends
            .push(Named::new(id, map.name.clone(), map.channels));
    }
    if bridge.started_on() == CardClock::Ptp && !mapping.sends.is_empty() {
        let jitter = bridge.ptp_status().map(|s| s.follower.jitter_ns);
        if let Some(note) = jitter.and_then(noisy_sends_note) {
            eprintln!("{note}");
        }
    }
    let mut browser = match mapping.receives.is_empty() {
        true => None,
        false => match crate::start_browser(interface, lookup) {
            Ok(browser) => Some(browser),
            Err(error) => return Started::Refused(error.to_string()),
        },
    };
    for receive in &mapping.receives {
        let first = receive.channels.first as u16 - 1;
        let spec = FeedSpec {
            name: receive.stream.clone(),
            description: None,
            map: (first..first + receive.channels.size() as u16)
                .map(Some)
                .collect(),
        };
        match bridge.add_feed(spec) {
            Ok(id) => streams
                .feeds
                .push(Named::new(id, receive.stream.clone(), receive.channels)),
            Err(error) => return Started::Refused(bridge_words(error)),
        }
    }
    Started::Ran(main_loop(bridge, browser.as_mut(), &mut streams, args))
}

/// Prints what the bridge told since last asked, in order; the stream it
/// stopped for, if it did. A send opened again under PTP is printed just
/// before the reopen is told of (reopened, or failed), where it came.
fn say_events(bridge: &Bridge, streams: &Streams, said: &mut HashSet<u32>) -> Option<String> {
    for event in bridge.events() {
        let told = match event {
            Event::Told(told) => told,
            Event::Stopped(stopped) => return Some(stopped_words(&stopped)),
            Event::CardStale | Event::Reattached => continue,
        };
        match told {
            Told::TookPtp { .. } => said.clear(),
            Told::SendsReopened | Told::ReopenFailed { .. } => {
                for send in &streams.sends {
                    if said.contains(&send.id.0) {
                        continue;
                    }
                    if let Some(description) = bridge.send_description(send.id) {
                        eprintln!("Sending {description} from outputs {}", send.range);
                        said.insert(send.id.0);
                    }
                }
            }
            _ => {}
        }
        eprintln!("{}", told_words(&told));
    }
    None
}

fn main_loop(
    bridge: &Bridge,
    mut browser: Option<&mut paradiso::browse::Browser>,
    streams: &mut Streams,
    args: &CardArgs,
) -> crate::Result<()> {
    let until = crate::deadline(args.seconds);
    let mut events = Vec::new();
    let mut next_report = local_now_ns() + 1_000_000_000;
    // The sends whose line was printed since the last takeover.
    let mut said: HashSet<u32> = streams.sends.iter().map(|send| send.id.0).collect();
    // The description given each receive, as found by the browser.
    let mut given: Vec<Option<StreamInfo>> = vec![None; streams.feeds.len()];
    let mut told_refused = false;
    while !crate::stopped() && local_now_ns() < until {
        if let Some(stopped) = say_events(bridge, streams, &mut said) {
            return Err(stopped.into());
        }
        match &mut browser {
            Some(browser) => {
                browser.poll(&mut events)?;
                events.clear();
                for (feed, given) in streams.feeds.iter().zip(&mut given) {
                    let found = browser.find(&feed.name);
                    // Remembered, not acted on: as before the bridge, a
                    // running stream ends only when its packets stop.
                    if found != *given {
                        bridge
                            .remember_description(feed.id, found.clone())
                            .map_err(bridge_words)?;
                        *given = found;
                    }
                }
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }

        let now = local_now_ns();
        if now < next_report {
            continue;
        }
        next_report += 1_000_000_000;
        let state = bridge.state();
        if !told_refused && state.realtime_refused {
            told_refused = true;
            eprintln!(
                "Real-time scheduling was refused; the card may miss frames when the Mac is busy."
            );
        }
        let ptp = bridge.ptp_status().map(|status| crate::ptp_line(&status));
        println!("{}", streams.status_line(&state, ptp.as_deref()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card_report::packets_since;

    #[test]
    fn a_link_offset_below_the_least_delay_is_said_to_be_raised() {
        let note = super::link_offset_raised(1.0).expect("1 ms is raised");
        assert!(note.contains("5 ms (240 frames)"), "{note}");
        assert!(super::link_offset_raised(0.0).is_some());
        assert!(super::link_offset_raised(4.9).is_some());
        assert_eq!(super::link_offset_raised(5.0), None);
        assert_eq!(super::link_offset_raised(10.0), None);
    }
    #[test]
    fn a_reopened_send_is_counted_from_zero_on_the_status_line() {
        // The status line's count for the second after.
        assert_eq!(packets_since(1_000, 5_000), 1_000);
        assert_eq!(packets_since(6_000, 5_000), 1_000);
        assert_eq!(packets_since(0, 5_000), 0);
    }

    #[test]
    fn whole_24_bit_steps_survive_l24_bit_for_bit() {
        // The bench's --steps24 signal (k / 2^23, 1 <= |k| <= 838) through
        // a send's encoding and a receive's decoding.
        use paradiso::proto::pcm::{decode_f32, encode_f32, Encoding};
        let samples: Vec<f32> = (-838i32..=838)
            .filter(|k| *k != 0)
            .map(|k| k as f32 / 8_388_608.0)
            .collect();
        let mut bytes = vec![0u8; samples.len() * 3];
        assert_eq!(encode_f32(Encoding::L24, &samples, &mut bytes), bytes.len());
        let mut back = vec![1.0f32; samples.len()];
        assert_eq!(decode_f32(Encoding::L24, &bytes, &mut back), samples.len());
        for (a, b) in samples.iter().zip(&back) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        assert!(samples.iter().all(|s| s.abs() <= 1e-4));
    }

    #[test]
    fn under_free_run_ptp_that_cannot_start_is_done_without() {
        let note = ptp_unless_free_run(Some("address in use"), true).unwrap();
        assert!(note.unwrap().contains("address in use"));
        assert_eq!(
            ptp_unless_free_run(Some("address in use"), false),
            Err("address in use".to_string())
        );
        assert_eq!(ptp_unless_free_run(None, true), Ok(None));
        assert_eq!(ptp_unless_free_run(None, false), Ok(None));
    }

    #[test]
    fn the_bridges_refusals_read_as_they_did_before_they_had_their_own_kinds() {
        use paradiso_card_bridge::rules::Stopped;
        use paradiso_card_bridge::state::BridgeThread;
        // In the system's or the card's own words.
        for text in ["no route to host", "kAudioHardwareIllegalOperationError"] {
            assert_eq!(bridge_words(BridgeError::Card(text.into())), text);
            assert_eq!(bridge_words(BridgeError::Ptp(text.into())), text);
            assert_eq!(bridge_words(BridgeError::Send(text.into())), text);
            assert_eq!(bridge_words(BridgeError::Spawn(text.into())), text);
        }
        let stopped = |why, failed| bridge_words(BridgeError::Stopped { why, failed });
        assert_eq!(stopped(None, None), "the bridge has stopped");
        assert_eq!(
            stopped(Some(Stopped::Busy(4242)), None),
            "the bridge has stopped"
        );
        assert_eq!(
            stopped(Some(Stopped::Failed), Some(BridgeThread::Main)),
            "a thread of the bridge failed"
        );
        assert_eq!(
            stopped(Some(Stopped::Failed), Some(BridgeThread::RealTime)),
            "the card's thread failed; the card is released"
        );
        let resize = |asked, grow| bridge_words(BridgeError::ResizeTimedOut { asked, grow });
        assert_eq!(
            resize((16, 18), false),
            "the card did not take 16 in, 18 out within 5 s"
        );
        assert_eq!(
            resize((16, 18), true),
            "the card did not grow to 16 in, 18 out within 5 s"
        );
        assert!(bridge_words(BridgeError::NoMaster).starts_with("no PTP master on this network;"));
        assert_eq!(
            bridge_words(BridgeError::NotInstalled),
            AttachError::NotInstalled.to_string()
        );
    }

    #[test]
    fn a_card_owned_by_the_cielo_engine_says_to_stop_the_paradiso_service() {
        let other = owned_words(4242, Some("Logic Pro X"));
        assert_eq!(
            other,
            "Another program (process 4242) is using the Paradiso sound card."
        );
        assert_eq!(owned_words(4242, None), other);
        let cielo = owned_words(4242, Some("cielo"));
        assert!(cielo.starts_with(&other), "{cielo}");
        assert!(
            cielo.ends_with("stop the Paradiso service first."),
            "{cielo}"
        );
    }
}
