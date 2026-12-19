// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway card`: owns the Anyway Card (on macOS, or the Anyway Card for
//! Windows) and runs AES67 receives onto its inputs and sends from its
//! outputs at once, with the card following the network's clock.
//!
//! The bridge between the card and the network is the library's
//! (`anyway_card_bridge::MacBridge`, `anyway_card_bridge::WinBridge`);
//! this is the command around it: the mapping, the card's size, the
//! browser that finds the streams, the words, and the status line each
//! second. What differs between the two systems is in [`system`].

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyway_stream::browse::Lookup;
use anyway_stream::net::local_now_ns;
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::ptp_service::PtpOptions;

use crate::card_report::{
    chosen_feed, clocking, noisy_sends_note, stopped_words, told_line, Named, Streams,
};
use crate::mapping::{self, Mapping, ReceiveMap, SendMap};
use anyway_card_bridge::{
    BridgeConfig, BridgeError, Capacity, CardClock, ClockPolicy, Event, FeedSpec, RateMismatch,
    SendId, SendSpec, Told,
};
use system::{
    after_run, busy_words, process_name, HostBridge, INPUT_LEAD, NAMES_SHOWN, NOT_INSTALLED,
    THIS_MACHINE,
};

/// What `anyway card` does differently on each system that has the card.
#[cfg(target_os = "macos")]
mod system {
    /// The bridge on the Mac's card.
    pub type HostBridge = anyway_card_bridge::MacBridge;

    /// The card's input lead (`anyway_card::DEFAULT_INPUT_LEAD`), in frames.
    pub const INPUT_LEAD: u32 = anyway_card::DEFAULT_INPUT_LEAD as u32;

    /// The machine whose clock a free-running card and its sends are on.
    pub const THIS_MACHINE: &str = "this Mac";

    /// What to say when the plug-in is not installed: someone who got the
    /// command from `cargo install` has no checkout, so the words say where
    /// the plug-in comes from and the commands that install it.
    pub const NOT_INSTALLED: &str = "The Anyway Card is not installed. `cargo install` does \
         not provide it: in a clone of https://github.com/Anyway-Audio/anyway-stream run \
         macos-driver/build.sh, then sudo macos-driver/install.sh (it restarts Core Audio); see \
         macos-driver/docs/sound-card.md.";

    /// The card's words for another program (`pid`) owning it.
    pub fn busy_words(pid: u32) -> String {
        anyway_card::AttachError::Busy { pid }.to_string()
    }

    /// The name of process `pid`, as `ps` gives it (its last path part).
    pub fn process_name(pid: u32) -> Option<String> {
        let out = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let name = text.trim().rsplit('/').next()?.to_string();
        (!name.is_empty()).then_some(name)
    }

    /// The card shows channel names (Core Audio's per-channel names).
    pub const NAMES_SHOWN: bool = true;

    /// Nothing more to tell after a run.
    pub fn after_run() {}
}

/// What `anyway card` does differently on each system that has the card.
#[cfg(windows)]
mod system {
    /// The bridge on the Anyway Card for Windows.
    pub type HostBridge = anyway_card_bridge::WinBridge;

    /// The least input lead the bridge keeps on the card, in frames (the
    /// driver may ask for more, in its registry key).
    pub const INPUT_LEAD: u32 = anyway_card_bridge::WIN_INPUT_LEAD;

    /// The machine whose clock a free-running card and its sends are on.
    pub const THIS_MACHINE: &str = "this PC";

    /// What to say when the card's control device is not there: the
    /// driver is built and installed from a clone of the repository.
    pub const NOT_INSTALLED: &str = "The Anyway Card for Windows is not installed, or its \
         device is not started. `cargo install` does not provide it: in a clone of \
         https://github.com/Anyway-Audio/anyway-stream see windows-driver/README.md for how \
         to build, sign and install it.";

    /// The words for another program (`pid`) owning the card, as the Mac's
    /// card says them.
    pub fn busy_words(pid: u32) -> String {
        format!("Another program (process {pid}) is using the Anyway Card.")
    }

    /// The name of process `pid`, as `tasklist` gives it, without `.exe`.
    pub fn process_name(pid: u32) -> Option<String> {
        let filter = format!("PID eq {pid}");
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        tasklist_name(&String::from_utf8_lossy(&out.stdout))
    }

    /// The image name in `tasklist /FO CSV /NH`'s first line
    /// (`"anyway-route.exe","4242",...`), without `.exe`; none for its
    /// `INFO:` line when no process matched.
    pub fn tasklist_name(text: &str) -> Option<String> {
        let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
        let image = line.strip_prefix('"')?.split('"').next()?;
        let name = match image.len().checked_sub(4) {
            Some(at) if image[at..].eq_ignore_ascii_case(".exe") => &image[..at],
            _ => image,
        };
        (!name.is_empty()).then(|| name.to_string())
    }

    /// The card's driver takes no channel names.
    pub const NAMES_SHOWN: bool = false;

    /// What the card's clock and output ring did in the run, for whoever
    /// sizes the card's delays or looks into its clock.
    pub fn after_run() {
        eprintln!("{}", stats_line(&anyway_card_bridge::win_card_stats()));
    }

    /// [`after_run`]'s words.
    pub fn stats_line(stats: &anyway_card_bridge::WinCardStats) -> String {
        let margin = match stats.least_output_margin {
            Some(frames) => {
                format!("output read at least {frames} frames behind the driver's writes")
            }
            None => "no output read was filled (nothing played into the card)".into(),
        };
        format!(
            "Card clock: local - counter {} ns at the start, {} ns at the end ({} to {} ns), \
             {} jumps; {margin}.",
            stats.offset_first_ns,
            stats.offset_last_ns,
            stats.offset_least_ns,
            stats.offset_most_ns,
            stats.clock_jumps
        )
    }
}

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
    /// Let samples beyond full scale through to the card's inputs.
    pub card_headroom: bool,
    /// `--rate-mismatch`, if given (else the mapping file's, else keep).
    pub rate_mismatch: Option<RateMismatch>,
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
             sends stay on {THIS_MACHINE}'s clock."
        ))),
        Some(error) => Err(error.to_string()),
    }
}

/// Whether the mapping names any channel itself (not only the names made
/// from the streams').
fn names_given(mapping: &Mapping) -> bool {
    mapping.receives.iter().any(|r| r.names.is_some())
        || mapping.sends.iter().any(|s| s.names.is_some())
}

/// What to say when `--link-offset-ms` asks for less than the card's
/// least delay (its input lead, a packet and 2 ms: on the Mac 288 frames,
/// 6 ms; on Windows 384, 8 ms), which receives are then read at.
fn link_offset_raised(ms: f64) -> Option<String> {
    // A copy of the bridge's own least delay (`least_delay` in
    // anyway-card-bridge's rt.rs, not public): the card's input lead,
    // which only the card's real-time side knows, plus a packet (48) and
    // 2 ms (96). The bridge's tests
    // `the_macs_card_reads_receives_at_least_288_frames_behind` (its
    // mac.rs) and `the_least_lead_reads_receives_under_the_commands_default_link_offset`
    // (its win.rs) pin the same frames as this file's tests.
    let least = INPUT_LEAD.saturating_add(48 + 96);
    let frames = (ms * 48.0).round() as u32;
    (frames < least).then(|| {
        format!(
            "--link-offset-ms {ms} is below the card's least delay: receives are read {} ms \
             ({least} frames) behind their timestamps.",
            least as f64 / 48.0
        )
    })
}

/// The words for a card another program (`pid`, named `name` if known)
/// owns; Anyway Route (called Cielo before the rename; a copy built before
/// it still reports itself as `cielo`) is stopped with the Anyway Stream
/// service.
fn owned_words(pid: u32, name: Option<&str>) -> String {
    let busy = busy_words(pid);
    match name {
        Some("cielo" | "anyway-route") => {
            format!("{busy} It is the Anyway Route engine: stop the Anyway Stream service first.")
        }
        _ => busy,
    }
}

/// The command's words for the bridge refusing.
fn bridge_words(error: BridgeError) -> String {
    match error {
        BridgeError::NotInstalled => NOT_INSTALLED.to_string(),
        BridgeError::Owned { pid: Some(pid), .. } => owned_words(pid, process_name(pid).as_deref()),
        BridgeError::Owned { pid: None, .. } => {
            "Another program is using the Anyway Card.".to_string()
        }
        BridgeError::Card(text)
        | BridgeError::Ptp(text)
        | BridgeError::Send(text)
        | BridgeError::Spawn(text) => text,
        BridgeError::NoMaster => "no PTP clock on this network, and this machine serves \
                                  none (it serves only on a wired link, and not with \
                                  --no-serve); AES67 receivers need one. Use a wired link, \
                                  or --free-run to send without one"
            .to_string(),
        other => other.to_string(),
    }
}

/// Reads and checks the mapping from the file and the flags.
fn read_mapping(args: &CardArgs) -> crate::Result<Mapping> {
    let text = match &args.file {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        ),
        None => None,
    };
    checked_mapping(text.as_deref(), args)
}

/// The mapping from the file's `text`, if there is a file, and the flags,
/// checked as the bridge would check its sends and feeds.
fn checked_mapping(text: Option<&str>, args: &CardArgs) -> crate::Result<Mapping> {
    let mut mapping = match text {
        Some(text) => mapping::from_toml(text)?,
        None => Mapping::default(),
    };
    mapping.merge_flags(&args.receives, &args.sends, args.inputs, args.outputs)?;
    mapping.check()?;
    // As the bridge will check them, before the card is owned.
    for map in &mapping.sends {
        send_spec(map).check().map_err(bridge_words)?;
    }
    for receive in &mapping.receives {
        feed_spec(receive).check().map_err(bridge_words)?;
    }
    if let Some(ms) = args.link_offset_ms {
        // As the bridge will check it (`BridgeConfig::check`), before the
        // card is owned.
        let mut offset =
            BridgeConfig::new(Ipv4Addr::UNSPECIFIED, ClockPolicy::Mac, Capacity::default());
        offset.link_offset_ms = Some(ms);
        if offset.check().is_err() {
            return Err(format!(
                "--link-offset-ms takes 0 to {}",
                BridgeConfig::MOST_LINK_OFFSET_MS
            )
            .into());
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
    let mut owned = HostBridge::own().map_err(bridge_words)?;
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
    eprintln!("Owning the Anyway Card: {inputs} in, {outputs} out.");
    if let Err(error) = owned
        .clear_names()
        .and_then(|()| owned.set_names(&mapping.input_names(), &mapping.output_names()))
    {
        eprintln!("Channel names not set: {}", bridge_words(error));
    } else if !NAMES_SHOWN && names_given(&mapping) {
        eprintln!("Channel names are not shown: the Anyway Card for Windows takes none.");
    }

    // The clock (see `clocking`).
    let clocked = clocking(
        args.free_run,
        args.stream_clock,
        !mapping.sends.is_empty(),
        options.grandmaster.then_some(options.priority1),
    );
    let capacity =
        Capacity::new(mapping.receives.len(), mapping.sends.len()).map_err(bridge_words)?;
    let mut config = BridgeConfig::new(interface, clocked.policy, capacity);
    // Serves whenever this machine's clock is the best on the network,
    // unless --no-serve (with --grandmaster, at --priority1 instead).
    crate::card_report::set_card_ptp(
        &mut config,
        &options,
        crate::NO_SERVE.load(std::sync::atomic::Ordering::Relaxed),
    );
    config.link_offset_ms = args.link_offset_ms;
    config.hold_delay = args.hold_delay;
    config.card_headroom = args.card_headroom;
    config.rate_mismatch = mapping.rate_mismatch_with(args.rate_mismatch);
    config.lock_wait_secs = clocked.lock_wait_secs;
    config.stream_timed_receives = clocked.stream_timed_receives;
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
            eprintln!("Free-running: the card and the sends on {THIS_MACHINE}'s clock{later}.")
        }
        _ => {}
    }

    let result = bridge_run(&bridge, interface, &lookup, &mapping, &args);
    let last = bridge.state();
    // The sends withdrawn, the streams left, the card released.
    match (bridge.stop(), result) {
        (Ok(()), Started::Ran(result)) => {
            eprintln!("Stopped: sends withdrawn, streams left, card released.");
            eprintln!("{}", engine_line(&last));
            after_run();
            result
        }
        (Ok(()), Started::Refused(error)) => Err(error.into()),
        (Err(error), _) => Err(bridge_words(error).into()),
    }
}

/// What the card's thread did in the run: the passes that found the card
/// had read past the inputs written, the longest gap between passes, and
/// (when there were any) the reads that waited for the card's output
/// writes and the sends put off for them.
fn engine_line(state: &anyway_card_bridge::BridgeState) -> String {
    let gap = match state.pass_gap_most_ns {
        Some(ns) => format!("{:.2} ms", ns as f64 / 1e6),
        None => "n/a".into(),
    };
    let waited = match (state.output_short, state.sends_put_off) {
        (0, 0) => String::new(),
        (reads, packets) => {
            let given_up = state.output_waits_given_up;
            format!(
                " Waited for the card's output writes in {reads} passes (most {} frames); \
                 {packets} {} put off, {given_up} {} given up.",
                state.output_short_most,
                if packets == 1 { "packet" } else { "packets" },
                if given_up == 1 { "wait" } else { "waits" }
            )
        }
    };
    format!(
        "Card thread: fell behind the card's inputs {} times (most {} frames); longest gap \
         between passes {gap}.{waited}",
        state.input_behind, state.input_deficit_most
    )
}

/// How the run went: refused before it ran (a send that could not open,
/// say: nothing else is said), or ran, and how it ended.
enum Started {
    Refused(String),
    Ran(crate::Result<()>),
}

/// The bridge's send for `map`.
fn send_spec(map: &SendMap) -> SendSpec {
    let mut spec = SendSpec::new(map.name.clone(), map.outputs());
    spec.destination = map.destination;
    spec.port = map.port.unwrap_or(5004);
    spec
}

/// The bridge's feed for `receive`: its stream's channels onto its range.
fn feed_spec(receive: &ReceiveMap) -> FeedSpec {
    let first = receive.channels.first as u16 - 1;
    let map = (first..first + receive.channels.size() as u16)
        .map(Some)
        .collect();
    FeedSpec::new(receive.stream.clone(), map)
}

/// Adds the mapping's sends and receives to the bridge, then prints what
/// it tells and the status line each second until stopped.
fn bridge_run(
    bridge: &HostBridge,
    interface: Ipv4Addr,
    lookup: &Lookup,
    mapping: &Mapping,
    args: &CardArgs,
) -> Started {
    let mut streams = Streams::default();
    for map in &mapping.sends {
        let id = match bridge.add_send(send_spec(map)) {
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
        if let Some(jitter) = bridge.noisy_ptp_jitter_ns() {
            eprintln!("{}", noisy_sends_note(jitter));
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
        match bridge.add_feed(feed_spec(receive)) {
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
fn say_events(
    bridge: &HostBridge,
    streams: &Streams,
    said: &mut HashSet<SendId>,
) -> Option<String> {
    for event in bridge.events() {
        let told = match event {
            Event::Told(told) => told,
            Event::Stopped(stopped) => return Some(stopped_words(&stopped)),
            // The card going stale and coming back, and anything else.
            _ => continue,
        };
        match told {
            Told::TookPtp { .. } => said.clear(),
            Told::SendsReopened | Told::ReopenFailed { .. } => {
                for send in &streams.sends {
                    if said.contains(&send.id) {
                        continue;
                    }
                    if let Some(description) = bridge.send_description(send.id) {
                        eprintln!("Sending {description} from outputs {}", send.range);
                        said.insert(send.id);
                    }
                }
            }
            _ => {}
        }
        if let Some(line) = told_line(&told) {
            eprintln!("{line}");
        }
    }
    None
}

fn main_loop(
    bridge: &HostBridge,
    mut browser: Option<&mut anyway_stream::browse::Browser>,
    streams: &mut Streams,
    args: &CardArgs,
) -> crate::Result<()> {
    let until = crate::deadline(args.seconds);
    let mut events = Vec::new();
    let mut next_report = local_now_ns() + 1_000_000_000;
    // The sends whose line was printed since the last takeover.
    let mut said: HashSet<SendId> = streams.sends.iter().map(|send| send.id).collect();
    // The description given each receive, as found by the browser.
    let mut given: Vec<Option<StreamInfo>> = vec![None; streams.feeds.len()];
    // Whether each receive's name was said to name more than one stream.
    let mut told_ambiguous = vec![false; streams.feeds.len()];
    let mut told_refused = false;
    while !crate::stopped() && local_now_ns() < until {
        if let Some(stopped) = say_events(bridge, streams, &mut said) {
            return Err(stopped.into());
        }
        match &mut browser {
            Some(browser) => {
                browser.poll(&mut events)?;
                events.clear();
                let each = streams
                    .feeds
                    .iter()
                    .zip(&mut given)
                    .zip(&mut told_ambiguous);
                for ((feed, given), told) in each {
                    // Never the first of several streams named so.
                    let choice = browser.choose(&feed.name).map(|c| c.map(|(s, _)| s));
                    let (found, said) = chosen_feed(&feed.name, choice, told);
                    if let Some(said) = said {
                        eprintln!("{said}");
                    }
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
                "Real-time scheduling was refused; the card may miss frames when {THIS_MACHINE} \
                 is busy."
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
    fn a_mapping_the_bridge_would_refuse_is_refused_as_it_is_read_before_the_card_is_owned() {
        let args = CardArgs {
            file: None,
            receives: Vec::new(),
            sends: Vec::new(),
            inputs: None,
            outputs: None,
            free_run: false,
            stream_clock: false,
            hold_delay: false,
            link_offset_ms: None,
            seconds: None,
            card_headroom: false,
            rate_mismatch: None,
        };
        let mapping = |send: &str| {
            format!(
                "[[send]]\nname = \"Program\"\nchannels = \"1-2\"\n{send}\n\n\
                 [[receive]]\nstream = \"Stage\"\nchannels = \"1-2\"\n"
            )
        };
        // The bridge's own checks of a send, with nothing but the mapping
        // (read before the card is owned, so it is not touched).
        let refused = checked_mapping(Some(&mapping("port = 0")), &args).unwrap_err();
        assert_eq!(refused.to_string(), "send \"Program\" has port 0");
        let refused =
            checked_mapping(Some(&mapping("destination = \"192.0.2.7\"")), &args).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "send \"Program\" has destination 192.0.2.7, not an IPv4 multicast address"
        );
        assert!(checked_mapping(Some(&mapping("port = 5004")), &args).is_ok());
    }

    #[test]
    fn a_link_offset_the_bridge_would_refuse_is_refused_in_the_commands_words() {
        let args = |ms: f64| CardArgs {
            file: None,
            receives: vec!["Stage@1-2".into()],
            sends: Vec::new(),
            inputs: None,
            outputs: None,
            free_run: false,
            stream_clock: false,
            hold_delay: false,
            link_offset_ms: Some(ms),
            seconds: None,
            card_headroom: false,
            rate_mismatch: None,
        };
        for ms in [500.5, 1000.0, -1.0, f64::NAN] {
            let refused = checked_mapping(None, &args(ms)).unwrap_err();
            assert_eq!(
                refused.to_string(),
                "--link-offset-ms takes 0 to 500",
                "{ms}"
            );
        }
        for ms in [5.0, 500.0] {
            assert!(checked_mapping(None, &args(ms)).is_ok(), "{ms}");
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_link_offset_below_the_least_delay_is_said_to_be_raised() {
        let note = super::link_offset_raised(1.0).expect("1 ms is raised");
        assert!(note.contains("6 ms (288 frames)"), "{note}");
        assert!(super::link_offset_raised(0.0).is_some());
        assert!(super::link_offset_raised(5.9).is_some());
        assert_eq!(super::link_offset_raised(6.0), None);
        assert_eq!(super::link_offset_raised(10.0), None);
    }

    #[test]
    #[cfg(windows)]
    fn a_link_offset_below_the_windows_cards_least_delay_is_said_to_be_raised() {
        let note = super::link_offset_raised(1.0).expect("1 ms is raised");
        assert!(note.contains("8 ms (384 frames)"), "{note}");
        assert!(super::link_offset_raised(7.9).is_some());
        assert_eq!(super::link_offset_raised(8.0), None);
        // The command's default, 10 ms, is not raised.
        assert_eq!(super::link_offset_raised(10.0), None);
    }

    #[test]
    #[cfg(windows)]
    fn a_process_is_named_from_tasklists_line() {
        use super::system::tasklist_name;
        assert_eq!(
            tasklist_name("\r\n\"anyway-route.exe\",\"4242\",\"Services\",\"0\",\"9,876 K\"\r\n")
                .as_deref(),
            Some("anyway-route")
        );
        assert_eq!(
            tasklist_name("\"CIELO.EXE\",\"7\",\"Console\",\"1\",\"1 K\"").as_deref(),
            Some("CIELO")
        );
        assert_eq!(
            tasklist_name("\"Registry\",\"120\",\"Services\",\"0\",\"1 K\"").as_deref(),
            Some("Registry")
        );
        assert_eq!(
            tasklist_name("INFO: No tasks are running which match the specified criteria.\r\n"),
            None
        );
        assert_eq!(tasklist_name(""), None);
    }

    #[test]
    #[cfg(windows)]
    fn the_cards_run_is_told_in_one_line() {
        let line = super::system::stats_line(&anyway_card_bridge::WinCardStats {
            clock_jumps: 0,
            offset_first_ns: -20_012_300,
            offset_last_ns: -20_012_250,
            offset_least_ns: -20_012_400,
            offset_most_ns: -20_012_200,
            least_output_margin: Some(312),
        });
        assert_eq!(
            line,
            "Card clock: local - counter -20012300 ns at the start, -20012250 ns at the end \
             (-20012400 to -20012200 ns), 0 jumps; output read at least 312 frames behind the \
             driver's writes."
        );
        let none = super::system::stats_line(&anyway_card_bridge::WinCardStats::default());
        assert!(none.contains("no output read was filled"), "{none}");
    }

    #[test]
    fn names_given_are_told_apart_from_names_made() {
        let args = CardArgs {
            file: None,
            receives: Vec::new(),
            sends: vec!["Out@1-2".into()],
            inputs: None,
            outputs: None,
            free_run: false,
            stream_clock: false,
            hold_delay: false,
            link_offset_ms: None,
            seconds: None,
            card_headroom: false,
            rate_mismatch: None,
        };
        let made = checked_mapping(None, &args).unwrap();
        assert!(!names_given(&made));
        let named = checked_mapping(
            Some("[[send]]\nname = \"Out\"\nchannels = \"1-2\"\nnames = [\"L\", \"R\"]\n"),
            &CardArgs {
                sends: Vec::new(),
                ..args
            },
        )
        .unwrap();
        assert!(names_given(&named));
    }
    #[test]
    fn the_post_run_line_gives_the_passes_behind_and_the_longest_gap() {
        let mut state = anyway_card_bridge::BridgeState::default();
        assert_eq!(
            engine_line(&state),
            "Card thread: fell behind the card's inputs 0 times (most 0 frames); longest gap \
             between passes n/a."
        );
        state.input_behind = 6;
        state.input_deficit_most = 553;
        state.pass_gap_most_ns = Some(15_500_000);
        assert_eq!(
            engine_line(&state),
            "Card thread: fell behind the card's inputs 6 times (most 553 frames); longest gap \
             between passes 15.50 ms."
        );
        state.output_short = 3;
        state.output_short_most = 210;
        state.sends_put_off = 7;
        state.output_waits_given_up = 1;
        assert_eq!(
            engine_line(&state),
            "Card thread: fell behind the card's inputs 6 times (most 553 frames); longest gap \
             between passes 15.50 ms. Waited for the card's output writes in 3 passes (most 210 \
             frames); 7 packets put off, 1 wait given up."
        );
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
        use anyway_stream::proto::pcm::{decode_f32, encode_f32, Encoding};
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
        use anyway_card_bridge::{BridgeThread, Stopped};
        // In the system's or the card's own words.
        for text in ["no route to host", "kAudioHardwareIllegalOperationError"] {
            assert_eq!(bridge_words(BridgeError::Card(text.into())), text);
            assert_eq!(bridge_words(BridgeError::Ptp(text.into())), text);
            assert_eq!(bridge_words(BridgeError::Send(text.into())), text);
            assert_eq!(bridge_words(BridgeError::Spawn(text.into())), text);
        }
        let stopped = |why, failed| bridge_words(BridgeError::stopped(why, failed));
        assert_eq!(stopped(None, None), "the bridge has stopped");
        assert_eq!(
            stopped(Some(Stopped::busy(Some(4242))), None),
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
        let resize = |asked, grow| bridge_words(BridgeError::resize_timed_out(asked, grow));
        assert_eq!(
            resize((16, 18), false),
            "the card did not take 16 in, 18 out within 5 s"
        );
        assert_eq!(
            resize((16, 18), true),
            "the card did not grow to 16 in, 18 out within 5 s"
        );
        let no_master = bridge_words(BridgeError::NoMaster);
        assert!(no_master.starts_with("no PTP clock on this network, and this machine serves none"));
        assert!(no_master.contains("--no-serve") && no_master.contains("--free-run"));
        // Not installed: the words name the repository and both commands.
        let words = bridge_words(BridgeError::NotInstalled);
        #[cfg(windows)]
        {
            assert!(words.starts_with("The Anyway Card for Windows is not installed"));
            for needed in ["cargo install", "windows-driver/README.md"] {
                assert!(words.contains(needed), "{words}");
            }
        }
        // Not installed: the words name the repository and both commands.
        #[cfg(target_os = "macos")]
        {
            assert!(words.starts_with("The Anyway Card is not installed."));
            for needed in [
                "cargo install",
                "macos-driver/build.sh",
                "sudo macos-driver/install.sh",
            ] {
                assert!(words.contains(needed), "{words}");
            }
        }
    }

    #[test]
    fn a_card_owned_by_anyway_route_says_to_stop_the_anyway_service() {
        let other = owned_words(4242, Some("Logic Pro X"));
        assert_eq!(
            other,
            "Another program (process 4242) is using the Anyway Card."
        );
        assert_eq!(owned_words(4242, None), other);
        // A card taken (also during a resize before start: the bridge gives
        // it as Owned) is told with the owner, and the hint where it is the
        // Cielo engine (above); this test's own process is not.
        let me = std::process::id();
        assert_eq!(
            bridge_words(BridgeError::owned(Some(me))),
            format!("Another program (process {me}) is using the Anyway Card.")
        );
        // A card that cannot name the process: none named.
        assert_eq!(
            bridge_words(BridgeError::owned(None)),
            "Another program is using the Anyway Card."
        );
        for owner in ["cielo", "anyway-route"] {
            let route = owned_words(4242, Some(owner));
            assert!(route.starts_with(&other), "{route}");
            assert!(
                route.ends_with("stop the Anyway Stream service first."),
                "{route}"
            );
        }
    }
}
