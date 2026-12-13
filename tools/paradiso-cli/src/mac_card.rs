// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso card`: owns the Paradiso sound card on macOS and runs AES67
//! receives onto its inputs and sends from its outputs at once, with the
//! card following the network's clock.
//!
//! The real-time thread and the main thread's rules are the library's
//! (`paradiso_card_bridge::rt` and `paradiso_card_bridge::main_thread`);
//! this is the command around them: the mapping, the card's size, the PTP
//! service and the browser, the words, and the status line each second.

use std::fmt::Display;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

use paradiso::browse::{Browser, Lookup};
use paradiso::clock::{ClockModel, ClockSource};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::sdp::StreamInfo;
use paradiso::ptp_service::{PtpOptions, PtpService};
use paradiso::receive_session::{ReceiveOptions, ReceiveSession};
use paradiso::send_session::{SendConfig, SendSession};
use paradiso_card::control;
use paradiso_card::{AttachError, Card};

use crate::card_report::{
    noisy_sends_note, status_line, stopped_words, told_words, CardLine, ClockLine, StreamLine,
    StreamState,
};
use crate::mapping::{self, Mapping};
use paradiso_card_bridge::bridge;
use paradiso_card_bridge::main_thread::{Main, Network, Receive, Told};
use paradiso_card_bridge::rt::{
    queue_sizes, run_engine, take_peak, timebase, Capacity, Clock, Engine, HandBack, Returned,
    RtCard, SendSlot, Shared, LEAST_DELAY,
};
use paradiso_card_bridge::rules::{settle_why, CardClock, SettleTimer};
use paradiso_card_bridge::state::SendSpec;

/// The card settling longer than this is worth saying why.
const LONG_SETTLE_NS: i64 = 10_000_000_000;

/// How long the card may take to change its size at start.
const RESIZE_NS: i64 = 5_000_000_000;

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

// ------------------------------------------------------------ the main side

/// The command's network, as the main thread uses it: the PTP service if
/// there is one, the browser if there are receives, and the mapping's sends.
pub struct Live {
    interface: Ipv4Addr,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    browser: Option<Browser>,
    mapping: Mapping,
    /// The lines of the sends opened by the main thread, printed with what
    /// it tells of them (see [`say_told`]).
    opened: Vec<String>,
}

impl Network for Live {
    type Session = ReceiveSession;
    type Send = SendSlot;

    fn has_ptp(&self) -> bool {
        self.ptp.is_some()
    }

    fn ptp_model(&self) -> Option<ClockModel> {
        self.ptp.as_ref().and_then(|ptp| ptp.clock())
    }

    fn ptp_jitter_ns(&self) -> f64 {
        self.ptp
            .as_ref()
            .map_or(0.0, |ptp| ptp.status().follower.jitter_ns)
    }

    fn ptp_grandmaster(&self) -> String {
        self.ptp
            .as_ref()
            .map(|ptp| ptp.status().grandmaster().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    fn ptp_clock(&self) -> Option<Arc<dyn ClockSource>> {
        self.ptp.clone().map(|ptp| ptp as Arc<dyn ClockSource>)
    }

    fn find(&self, slot: usize) -> Option<StreamInfo> {
        let name = &self.mapping.receives.get(slot)?.stream;
        self.browser.as_ref().and_then(|browser| browser.find(name))
    }

    /// The command finds its streams with its browser.
    fn describe(&mut self, _: usize, _: Option<StreamInfo>) {}

    fn start(
        &mut self,
        stream: &StreamInfo,
        with_ptp: bool,
        options: ReceiveOptions,
    ) -> Result<ReceiveSession, String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        ReceiveSession::start(self.interface, stream, ptp, options).map_err(|e| e.to_string())
    }

    fn open_sends(&mut self, model: ClockModel) -> Result<Vec<SendSlot>, String> {
        open_sends(
            self.interface,
            &self.mapping,
            self.domain,
            self.ptp.clone(),
            model,
            &mut self.opened,
        )
        .map_err(|e| e.to_string())
    }

    fn open_send(
        &mut self,
        spec: &SendSpec,
        with_ptp: bool,
        model: ClockModel,
    ) -> Result<(SendSlot, StreamInfo), String> {
        let ptp = self.ptp.clone().filter(|_| with_ptp);
        bridge::open_send(self.interface, self.domain, ptp, spec, model)
    }
}

/// Starts the PTP service; under --free-run, a service that cannot start
/// (its ports taken, say) is done without, with a note to print, since free
/// running is the way out then.
fn ptp_unless_free_run<T, E: Display>(
    started: Result<T, E>,
    free_run: bool,
) -> Result<(Option<T>, Option<String>), E> {
    match started {
        Ok(ptp) => Ok((Some(ptp), None)),
        Err(error) if free_run => Ok((
            None,
            Some(format!(
                "PTP could not start ({error}); free-running without it: the card and the \
                 sends stay on this Mac's clock."
            )),
        )),
        Err(error) => Err(error),
    }
}

/// Packets sent in the last second, from a send's count now and a second
/// ago. A send reopened under PTP counts from 0 again (the real-time thread
/// sets its count to 0 as it takes the new sends): its count then is all
/// it sent since.
fn packets_since(sent: u64, before: u64) -> u64 {
    if sent >= before {
        sent - before
    } else {
        sent
    }
}

/// What to say when `--link-offset-ms` asks for less than the card's least
/// delay ([`LEAST_DELAY`], 5 ms), which receives are then read at.
fn link_offset_raised(ms: f64) -> Option<String> {
    let frames = (ms * 48.0).round() as u32;
    (frames < LEAST_DELAY).then(|| {
        format!(
            "--link-offset-ms {ms} is below the card's least delay: receives are read {} ms \
             ({LEAST_DELAY} frames) behind their timestamps.",
            LEAST_DELAY as f64 / 48.0
        )
    })
}

/// The highest (input, output) channel the mapping names.
fn needs(mapping: &Mapping) -> (u32, u32) {
    let inputs = mapping.receives.iter().map(|r| r.channels.last).max();
    let outputs = mapping.sends.iter().map(|s| s.channels.last).max();
    (inputs.unwrap_or(0), outputs.unwrap_or(0))
}

/// Sizes the card as the mapping asks, waiting for the change to land.
fn size_card(card: &mut Card, mapping: &Mapping) -> crate::Result<()> {
    let (inputs, outputs) = Card::channels(card);
    let want = mapping.card_size((inputs as u32, outputs as u32));
    if want == (inputs as u32, outputs as u32) {
        return Ok(());
    }
    control::set_channels(want.0, want.1)?;
    eprintln!(
        "Sizing the card to {} in, {} out (from {inputs} in, {outputs} out)...",
        want.0, want.1
    );
    let give_up = local_now_ns() + RESIZE_NS;
    while local_now_ns() < give_up {
        // The heartbeat (it does nothing until the card is ours again).
        card.publish_clock(1.0);
        std::thread::sleep(Duration::from_millis(100));
        match card.reattach() {
            Ok(()) if Card::channels(card) == (want.0 as usize, want.1 as usize) => return Ok(()),
            Ok(()) => {}
            Err(error @ AttachError::Busy { .. }) => return Err(error.into()),
            Err(_) => {}
        }
    }
    Err(format!(
        "the card did not take {} in, {} out within 5 s",
        want.0, want.1
    )
    .into())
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
    if !control::installed() {
        return Err(AttachError::NotInstalled.into());
    }
    let mut card = Card::own()?;
    // From here until the real-time thread runs, the heartbeat is kept up
    // by hand: another program may take a card whose owner is silent for 2 s.
    size_card(&mut card, &mapping)?;
    card.publish_clock(1.0);
    let (inputs, outputs) = Card::channels(&card);
    eprintln!("Owning the Paradiso sound card: {inputs} in, {outputs} out.");
    if let Err(error) = control::clear_names()
        .and_then(|()| control::set_names(&mapping.input_names(), &mapping.output_names()))
    {
        eprintln!("Channel names not set: {error}");
    }
    card.publish_clock(1.0);

    // The clock. With --stream-clock PTP is started only for sends that
    // need it; with --free-run it is started but not waited for, and takes
    // the clock if it locks later.
    let use_ptp = !args.stream_clock || (!mapping.sends.is_empty() && !args.free_run);
    let ptp = match use_ptp {
        true => {
            let (ptp, note) =
                ptp_unless_free_run(PtpService::start(interface, options), args.free_run)?;
            if let Some(note) = note {
                eprintln!("{note}");
            }
            ptp.map(Arc::new)
        }
        false => None,
    };
    let locked = match &ptp {
        Some(ptp) if !args.free_run => wait_for_lock(&card, ptp, 15),
        _ => None,
    };
    if crate::stopped() {
        return Ok(());
    }
    let (clock, engine_clock, send_model) = match (locked, &ptp) {
        (Some(model), Some(ptp)) => (CardClock::Ptp, Clock::Source(ptp.clone()), Some(model)),
        _ if mapping.sends.is_empty() => (CardClock::Waiting, Clock::None, None),
        _ if args.free_run => {
            let model = ClockModel::fixed(local_now_ns(), net::system_tai_ns());
            (CardClock::Mac, Clock::Fixed(model), Some(model))
        }
        _ => {
            return Err("no PTP master on this network; AES67 receivers need one. \
                        Add --grandmaster to serve the clock from this machine, or \
                        --free-run to send without one"
                .into())
        }
    };
    let later = match ptp.is_some() {
        true => " until PTP locks",
        false => "",
    };
    match clock {
        CardClock::Waiting => {
            eprintln!("No PTP lock: the card follows the first stream's own clock{later}.")
        }
        CardClock::Mac => {
            eprintln!("Free-running: the card and the sends on this Mac's clock{later}.")
        }
        _ => {}
    }

    let sends = match send_model {
        Some(model) => {
            let mut opened = Vec::new();
            let sends = open_sends(
                interface,
                &mapping,
                options.domain,
                ptp.clone().filter(|_| clock == CardClock::Ptp),
                model,
                &mut opened,
            );
            for line in opened {
                eprintln!("{line}");
            }
            sends?
        }
        None => Vec::new(),
    };
    if clock == CardClock::Ptp && !sends.is_empty() {
        if let Some(note) = ptp
            .as_ref()
            .and_then(|ptp| noisy_sends_note(ptp.status().follower.jitter_ns))
        {
            eprintln!("{note}");
        }
    }
    card.publish_clock(1.0);
    let browser = match mapping.receives.is_empty() {
        true => None,
        false => Some(crate::start_browser(interface, &lookup)?),
    };
    card.publish_clock(1.0);

    // The real-time thread.
    timebase();
    // Room for exactly the mapping's receives and sends.
    let capacity = Capacity {
        feeds: mapping.receives.len(),
        sends: mapping.sends.len(),
    };
    let shared = Arc::new(Shared::new(capacity));
    let engine = Engine::new(RtCard::new(card), engine_clock, capacity, shared.clone());
    let (commands_room, back_room) = queue_sizes(capacity);
    let (to_engine, commands) = sync_channel(commands_room);
    let (back, returned) = sync_channel(back_room);
    let back = HandBack::new(back, capacity);
    let needs = needs(&mapping);
    let thread = std::thread::Builder::new()
        .name("paradiso-card".into())
        .spawn(move || run_engine(engine, sends, commands, back, needs))?;

    let mut main = Main::new(
        Live {
            interface,
            domain: options.domain,
            ptp,
            browser,
            mapping: mapping.clone(),
            opened: Vec::new(),
        },
        options.domain,
        ReceiveOptions {
            stream_clock: args.stream_clock,
            hold_delay: args.hold_delay,
            read_behind_frames: args.link_offset_ms.map(|ms| (ms * 48.0).round() as u32),
        },
        clock,
        mapping
            .receives
            .iter()
            .map(|r| Receive::new(r.stream.clone(), r.channels.into()))
            .collect(),
        to_engine,
        !mapping.sends.is_empty(),
    );
    let result = main_loop(&mut main, &shared, &mapping, &returned, &args, &thread);

    // Stop the real-time thread (it drops the sends, withdrawing their
    // announcements), then leave the streams, then release the card.
    shared.stop.store(true, Ordering::Relaxed);
    let joined = thread.join();
    // A send that has sent a packet has announced itself (its first
    // send_next announces); its count is set to 0 when it takes over.
    main.let_go_superseded(|index| {
        shared
            .sends
            .get(index)
            .is_some_and(|counters| counters.sent.load(Ordering::Relaxed) > 0)
    });
    main.receives.clear();
    while returned.try_recv().is_ok() {}
    match joined {
        Ok(engine) => {
            drop(engine);
            eprintln!("Stopped: sends withdrawn, streams left, card released.");
            result
        }
        Err(_) => Err("the card's thread failed; the card is released".into()),
    }
}

/// Waits up to `seconds` for a PTP lock, as `paradiso send` does, keeping
/// the card's heartbeat up meanwhile.
fn wait_for_lock(card: &Card, ptp: &PtpService, seconds: u64) -> Option<ClockModel> {
    let give_up = local_now_ns() + seconds as i64 * 1_000_000_000;
    let mut said = false;
    while !crate::stopped() && local_now_ns() < give_up {
        card.publish_clock(1.0);
        if let Some(model) = ptp.clock() {
            eprintln!("{}", crate::ptp_line(&ptp.status()));
            return Some(model);
        }
        if !said {
            eprintln!("PTP: waiting up to {seconds} s for a lock...");
            said = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Opens the mapping's sends on `model`, under `ptp` if given; the line
/// to print for each send opened goes to `opened`, also when a later one
/// fails.
fn open_sends(
    interface: Ipv4Addr,
    mapping: &Mapping,
    domain: u8,
    ptp: Option<Arc<PtpService>>,
    model: ClockModel,
    opened: &mut Vec<String>,
) -> crate::Result<Vec<SendSlot>> {
    let mut sends = Vec::with_capacity(mapping.sends.len());
    for map in &mapping.sends {
        let session = SendSession::open(
            interface,
            SendConfig {
                name: map.name.clone(),
                destination: map.destination,
                port: map.port.unwrap_or(5004),
                channels: map.channels.size() as u16,
                domain,
            },
            ptp.clone(),
            model,
        )?;
        opened.push(format!(
            "Sending {} from outputs {}",
            session.stream(),
            map.channels
        ));
        sends.push(SendSlot::new(
            session,
            (map.channels.first - 1) as usize,
            map.channels.size() as usize,
        ));
    }
    Ok(sends)
}

/// Prints what the main thread told since last asked, in order. The lines
/// of sends it opened were kept by [`Live::open_sends`]: each open is told of
/// (reopened, or failed) straight after, so they are printed just before
/// that, where they came.
fn say_told(main: &mut Main<Live>) {
    for told in main.take_told() {
        if matches!(told, Told::SendsReopened | Told::ReopenFailed { .. }) {
            for line in main.net.opened.drain(..) {
                eprintln!("{line}");
            }
        }
        eprintln!("{}", told_words(&told));
    }
}

fn main_loop(
    main: &mut Main<Live>,
    shared: &Shared,
    mapping: &Mapping,
    returned: &Receiver<Returned>,
    args: &CardArgs,
    thread: &std::thread::JoinHandle<Engine<RtCard>>,
) -> crate::Result<()> {
    let until = crate::deadline(args.seconds);
    let mut settle = SettleTimer::default();
    let needs = needs(mapping);
    let mut events = Vec::new();
    let mut next_report = local_now_ns() + 1_000_000_000;
    let mut last_sent = vec![0u64; mapping.sends.len()];
    let mut told_refused = false;
    while !crate::stopped() && local_now_ns() < until {
        if let Some(stopped) = shared.stopped(needs) {
            return Err(stopped_words(&stopped).into());
        }
        if thread.is_finished() {
            // It ends on its own only for a reason it gives, or by failing.
            return Err(match shared.stopped(needs) {
                Some(stopped) => stopped_words(&stopped).into(),
                None => "the card's thread ended unexpectedly".into(),
            });
        }
        // What the real-time thread let go of is dropped here (sends
        // dropped are withdrawn), a late PTP lock is judged, and the sends
        // are opened again when due.
        main.housekeeping(returned, local_now_ns());
        say_told(main);
        match &mut main.net.browser {
            Some(browser) => {
                browser.poll(&mut events)?;
                events.clear();
                let now = local_now_ns();
                for slot in 0..main.receives.len() {
                    main.look_after(slot, now);
                    say_told(main);
                }
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
        if !told_refused && shared.realtime_refused.load(Ordering::Relaxed) {
            told_refused = true;
            eprintln!(
                "Real-time scheduling was refused; the card may miss frames when the Mac is busy."
            );
        }

        let now = local_now_ns();
        if now < next_report {
            continue;
        }
        next_report += 1_000_000_000;
        let line_state = shared.line_state.load(Ordering::Relaxed);
        let settled_for = settle.settling_for(line_state == 1, main.clock, now);
        let clock = match (line_state, main.clock) {
            (0, _) => ClockLine::Waiting,
            (1, CardClock::Waiting) => ClockLine::Held,
            (1, clock) if settled_for.is_some_and(|ns| ns > LONG_SETTLE_NS) => {
                ClockLine::SettlingLong {
                    clock,
                    seconds: (settled_for.unwrap_or(0) / 1_000_000_000) as u64,
                    why: settle_why(
                        shared.card_idle.load(Ordering::Relaxed),
                        clock,
                        main.net
                            .ptp
                            .as_ref()
                            .map(|ptp| ptp.status().follower.jitter_ns),
                    ),
                }
            }
            (1, clock) => ClockLine::Settling(clock),
            (_, CardClock::Ptp) => match &main.net.ptp {
                Some(ptp) => ClockLine::Ptp(crate::ptp_line(&ptp.status())),
                None => ClockLine::Settling(CardClock::Ptp),
            },
            (_, CardClock::Stream) => ClockLine::StreamTimed(
                main.clock_owner
                    .map(|slot| main.receives[slot].name.clone())
                    .unwrap_or_default(),
            ),
            (_, CardClock::Mac) => ClockLine::FreeRunning,
            (_, CardClock::Waiting) => ClockLine::Held,
        };
        let lead = shared.lead_min.swap(i64::MAX, Ordering::Relaxed);
        let card = CardLine {
            clock,
            resyncs: shared.resyncs.load(Ordering::Relaxed),
            input_missing: shared.input_missing.load(Ordering::Relaxed),
            lead_frames: (lead != i64::MAX).then_some(lead),
            feeds_too_wide: shared.too_wide.load(Ordering::Relaxed),
            waiting_for_card: shared.waiting_for_card.load(Ordering::Relaxed),
        };
        let mut streams = Vec::new();
        for (slot, receive) in main.receives.iter_mut().enumerate() {
            let peak = take_peak(&shared.receive_peaks[slot]);
            let state = match &receive.running {
                Some(running) if running.fed => {
                    let stats = running.session.stats();
                    let state = StreamState::Receiving {
                        packets: stats.packets - receive.last.packets,
                        lost: stats.lost,
                        late: stats.too_late,
                        peak,
                    };
                    receive.last = stats;
                    state
                }
                _ => StreamState::Silent(receive.silence.clone()),
            };
            streams.push(StreamLine {
                name: receive.name.clone(),
                range: receive.range.into(),
                state,
            });
        }
        for (index, map) in mapping.sends.iter().enumerate() {
            let counters = &shared.sends[index];
            let sent = counters.sent.load(Ordering::Relaxed);
            streams.push(StreamLine {
                name: map.name.clone(),
                range: map.channels,
                state: StreamState::Sending {
                    packets: packets_since(sent, last_sent[index]),
                    peak: take_peak(&counters.peak),
                    silent: counters.silent.load(Ordering::Relaxed),
                },
            });
            last_sent[index] = sent;
        }
        println!("{}", status_line(&card, &streams));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let refused: Result<u8, &str> = Err("address in use");
        let (ptp, note) = ptp_unless_free_run(refused, true).unwrap();
        assert_eq!(ptp, None);
        assert!(note.unwrap().contains("address in use"));
        assert_eq!(ptp_unless_free_run(refused, false), Err("address in use"));
        assert_eq!(
            ptp_unless_free_run(Ok::<u8, &str>(7), true),
            Ok((Some(7), None))
        );
        assert_eq!(
            ptp_unless_free_run(Ok::<u8, &str>(7), false),
            Ok((Some(7), None))
        );
    }
}
