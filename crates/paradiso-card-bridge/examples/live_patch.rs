// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Adds and removes streams on a running [`MacBridge`] while audio runs.
//!
//!     live_patch --interface ADDR [--domain N] [--seconds N] [--grow-at N]
//!
//! Owns the Paradiso sound card (sized to at least 4 in, 4 out; never
//! shrunk), starts the bridge on PTP with this Mac as grandmaster
//! (priority1 1) on the domain (100 by default), this Mac's clock until PTP
//! takes over, and adds send A from outputs 1-2 and feed A, A's own stream
//! described from A's own description, onto inputs 1-2. Then, 5 s apart:
//!
//! - at 15, 30 and 45 s: adds send B (outputs 3-4) and feed B (B's stream
//!   onto inputs 3-4); 5 s later removes feed B; 5 s later removes send B;
//! - at 60 s: adds send D of outputs 2 and 1 (a swapped pair, fed nowhere);
//!   at 65 s removes it;
//! - at `--grow-at` (if given): adds send C from outputs 9-10, which grows a
//!   card of fewer outputs (Core Audio rebuilds the device), and prints how
//!   long the grow took and whether the card stayed owned by this process
//!   throughout; 5 s later removes C.
//!
//! Every action is printed with the time since the start and the Unix time.
//! Once a second it prints a plain status line from [`BridgeState`]: the
//! clock, whether it is locked, resyncs, each feed's packets, lost and late
//! (or why it is silent) and each send's packets, and, for each send but A,
//! how much later than A's packet of the same RTP timestamp its packets
//! were heard (read here on ordinary threads, from sockets of this
//! program's own joined to each send's group): a send that ran a packet
//! behind A would read about +1000 us, and one whose timestamps stepped
//! would have packets no packet of A matches. It stops after `--seconds`
//! (70 by default).

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("live_patch drives the Paradiso sound card, which is macOS only");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn main() {
    if let Err(error) = mac::run() {
        eprintln!("live_patch: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use paradiso::net::{self, local_now_ns};
    use paradiso::proto::sdp::StreamInfo;
    use paradiso_card::Card;
    use paradiso_card_bridge::{
        BridgeConfig, BridgeState, Capacity, ClockPolicy, ClockState, Event, FeedId, FeedSpec,
        FeedState, MacBridge, SendId, SendSpec, Told, Waiting,
    };

    struct Args {
        interface: Ipv4Addr,
        domain: u8,
        seconds: u64,
        grow_at: Option<u64>,
    }

    fn args() -> Result<Args, String> {
        let usage = "usage: live_patch --interface ADDR [--domain N] [--seconds N] [--grow-at N]";
        let mut interface = None;
        let (mut domain, mut seconds, mut grow_at) = (100u8, 70u64, None);
        let mut given = std::env::args().skip(1);
        while let Some(flag) = given.next() {
            let value = given
                .next()
                .ok_or(format!("{flag} needs a value\n{usage}"))?;
            let bad = |_| format!("{flag}: {value:?} does not read\n{usage}");
            match flag.as_str() {
                "--interface" => interface = Some(value.parse().map_err(|_| bad(()))?),
                "--domain" => domain = value.parse().map_err(|_| bad(()))?,
                "--seconds" => seconds = value.parse().map_err(|_| bad(()))?,
                "--grow-at" => grow_at = Some(value.parse().map_err(|_| bad(()))?),
                _ => return Err(format!("unknown option {flag}\n{usage}")),
            }
        }
        Ok(Args {
            interface: interface.ok_or(format!("--interface is needed\n{usage}"))?,
            domain,
            seconds,
            grow_at,
        })
    }

    /// What is done, and when (seconds from the start).
    #[derive(Clone, Copy, Debug)]
    enum Action {
        AddB,
        RemoveFeedB,
        RemoveSendB,
        AddD,
        RemoveD,
        GrowC,
        RemoveC,
    }

    fn schedule(grow_at: Option<u64>) -> Vec<(u64, Action)> {
        let mut plan = Vec::new();
        for round in 0..3 {
            let at = 15 + 15 * round;
            plan.push((at, Action::AddB));
            plan.push((at + 5, Action::RemoveFeedB));
            plan.push((at + 10, Action::RemoveSendB));
        }
        plan.push((60, Action::AddD));
        plan.push((65, Action::RemoveD));
        if let Some(at) = grow_at {
            plan.push((at, Action::GrowC));
            plan.push((at + 5, Action::RemoveC));
        }
        plan.sort_by_key(|(at, _)| *at);
        plan
    }

    /// A feed fed from one of this program's own sends.
    struct Looped {
        name: &'static str,
        send: SendId,
        feed: Option<FeedId>,
        /// The send's description the feed was last given.
        given: Option<StreamInfo>,
    }

    struct Run {
        bridge: MacBridge,
        start: Instant,
        sends: Vec<(&'static str, SendId)>,
        loops: Vec<Looped>,
        heard: Heard,
    }

    /// One packet heard: the send's name, its RTP timestamp, when it came
    /// (local nanoseconds).
    type Packet = (&'static str, u32, i64);

    /// Each send's packets as heard on the network, set against send A's.
    struct Heard {
        interface: Ipv4Addr,
        packets: Sender<Packet>,
        from: Receiver<Packet>,
        /// Each listening send's stop flag, by name.
        listening: Vec<(&'static str, Arc<AtomicBool>)>,
        /// When each of A's recent packets came, by timestamp.
        a: HashMap<u32, i64>,
        /// Other sends' packets not yet matched with A's.
        waiting: Vec<Packet>,
        /// This second's, by send: how much later than A's each came (ns),
        /// and how many no packet of A matched.
        after_a: Vec<(&'static str, Vec<i64>, u64)>,
    }

    impl Heard {
        fn new(interface: Ipv4Addr) -> Heard {
            let (packets, from) = mpsc::channel();
            Heard {
                interface,
                packets,
                from,
                listening: Vec::new(),
                a: HashMap::new(),
                waiting: Vec::new(),
                after_a: Vec::new(),
            }
        }

        /// Listens to send `name`'s stream, on a thread of its own.
        fn listen(&mut self, name: &'static str, stream: &StreamInfo) {
            let stop = Arc::new(AtomicBool::new(false));
            self.listening.push((name, stop.clone()));
            let (group, port, interface) = (stream.destination, stream.port, self.interface);
            let packets = self.packets.clone();
            std::thread::spawn(move || {
                let Ok(socket) = net::open_receiver(group, port, interface, true) else {
                    return;
                };
                let mut buf = [0u8; 1500];
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(n) = socket.recv(&mut buf) {
                        let at = local_now_ns();
                        if n >= 12 {
                            let stamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                            let _ = packets.send((name, stamp, at));
                        }
                    }
                }
            });
        }

        fn stop(&mut self, name: &str) {
            for (_, stop) in self.listening.iter().filter(|(n, _)| *n == name) {
                stop.store(true, Ordering::Relaxed);
            }
            self.listening.retain(|(n, _)| *n != name);
        }

        /// Takes what was heard, and matches what it can with A's.
        fn take(&mut self) {
            let now = local_now_ns();
            while let Ok(packet) = self.from.try_recv() {
                match packet.0 {
                    "A" => {
                        self.a.insert(packet.1, packet.2);
                    }
                    _ => self.waiting.push(packet),
                }
            }
            self.a.retain(|_, at| now - *at < 2_000_000_000);
            let (a, after_a) = (&self.a, &mut self.after_a);
            self.waiting.retain(|&(name, stamp, at)| {
                let matched = a.get(&stamp);
                // Given up 200 ms after it came.
                if matched.is_none() && now - at < 200_000_000 {
                    return true;
                }
                let row = match after_a.iter().position(|(n, ..)| *n == name) {
                    Some(row) => row,
                    None => {
                        after_a.push((name, Vec::new(), 0));
                        after_a.len() - 1
                    }
                };
                match matched {
                    Some(a_at) => after_a[row].1.push(at - a_at),
                    None => after_a[row].2 += 1,
                }
                false
            });
        }

        /// This second's, in words; then forgotten.
        fn line(&mut self) -> String {
            let mut line = String::new();
            for (name, after, unmatched) in &mut self.after_a {
                after.sort_unstable();
                if let (Some(most), false) =
                    (after.iter().max_by_key(|d| d.abs()), after.is_empty())
                {
                    line += &format!(
                        " | {name} after A: median {:+.0} us, most {:+.0} us, {} packets",
                        after[after.len() / 2] as f64 / 1e3,
                        *most as f64 / 1e3,
                        after.len()
                    );
                }
                if *unmatched > 0 {
                    line += &format!(" | {name}: {unmatched} packets no packet of A matches");
                }
            }
            self.after_a.clear();
            line
        }
    }

    fn stamp(start: Instant) -> String {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        format!("[{:7.3} s | unix {unix:.3}]", start.elapsed().as_secs_f64())
    }

    impl Run {
        fn say(&self, what: impl AsRef<str>) {
            eprintln!("{} {}", stamp(self.start), what.as_ref());
        }

        fn add_send(&mut self, name: &'static str, outputs: Vec<u16>) -> Result<SendId, String> {
            let shown = outputs
                .iter()
                .map(|o| (o + 1).to_string())
                .collect::<Vec<_>>();
            let id = self
                .bridge
                .add_send(SendSpec::new(format!("Live Patch {name}"), outputs))
                .map_err(|e| format!("send {name}: {e}"))?;
            self.sends.push((name, id));
            if let Some(stream) = self.bridge.send_description(id) {
                self.heard.listen(name, &stream);
            }
            self.say(format!(
                "added send {name} from outputs {}",
                shown.join(",")
            ));
            Ok(id)
        }

        fn remove_send(&mut self, name: &str) -> Result<(), String> {
            let Some(at) = self.sends.iter().position(|(n, _)| *n == name) else {
                return Ok(());
            };
            let (_, id) = self.sends.remove(at);
            let packets = self.send_packets(id);
            self.bridge
                .remove_send(id)
                .map_err(|e| format!("send {name}: {e}"))?;
            self.loops.retain(|looped| looped.send != id);
            self.heard.stop(name);
            self.say(format!("removed send {name} ({packets} packets sent)"));
            Ok(())
        }

        fn send_packets(&self, id: SendId) -> u64 {
            let state = self.bridge.state();
            let found = state.sends.iter().find(|(send, _)| *send == id);
            found.map_or(0, |(_, send)| send.packets)
        }

        /// Feed `name`, from send `send`'s own stream, onto the card inputs
        /// from `first` (from 0).
        fn add_feed(&mut self, name: &'static str, send: SendId, first: u16) -> Result<(), String> {
            let given = self.bridge.send_description(send);
            let feed = self
                .bridge
                .add_feed({
                    let mut spec = FeedSpec::new(
                        format!("Live Patch {name}"),
                        vec![Some(first), Some(first + 1)],
                    );
                    spec.description = given.clone();
                    spec
                })
                .map_err(|e| format!("feed {name}: {e}"))?;
            self.loops.push(Looped {
                name,
                send,
                feed: Some(feed),
                given,
            });
            self.say(format!(
                "added feed {name} onto inputs {}-{}",
                first + 1,
                first + 2
            ));
            Ok(())
        }

        fn remove_feed(&mut self, name: &str) -> Result<(), String> {
            let Some(looped) = self.loops.iter_mut().find(|l| l.name == name) else {
                return Ok(());
            };
            if let Some(feed) = looped.feed.take() {
                self.bridge
                    .remove_feed(feed)
                    .map_err(|e| format!("feed {name}: {e}"))?;
            }
            self.loops.retain(|l| l.feed.is_some());
            self.say(format!("removed feed {name}"));
            Ok(())
        }

        /// A send opened again (PTP taking over from this Mac's clock) has a
        /// new description: its feed is given it at once.
        fn follow_sends(&mut self) -> Result<(), String> {
            for looped in &mut self.loops {
                let now = self.bridge.send_description(looped.send);
                if now.is_none() || now == looped.given {
                    continue;
                }
                if let Some(feed) = looped.feed {
                    self.bridge
                        .describe_feed(feed, now.clone())
                        .map_err(|e| format!("feed {}: {e}", looped.name))?;
                }
                looped.given = now;
                eprintln!(
                    "{} feed {} given send {}'s new description",
                    stamp(self.start),
                    looped.name,
                    looped.name
                );
            }
            Ok(())
        }

        fn say_events(&self) {
            for event in self.bridge.events() {
                let text = match event {
                    Event::Told { 0: told, .. } => told_text(&told),
                    Event::CardStale => "the card changed: waiting to attach again".into(),
                    Event::Reattached => {
                        let (i, o) = self.bridge.channels();
                        format!("the card is attached again: {i} in, {o} out")
                    }
                    Event::Stopped(stopped) => format!("the bridge stopped: {stopped:?}"),
                    other => format!("{other:?}"),
                };
                self.say(format!("event: {text}"));
            }
        }

        fn status_line(&self, state: &BridgeState) -> String {
            let feed_name = |id: FeedId| {
                let found = self.loops.iter().find(|l| l.feed == Some(id));
                found.map_or("?", |l| l.name)
            };
            let send_name = |id: SendId| {
                let found = self.sends.iter().find(|(_, send)| *send == id);
                found.map_or("?", |(name, _)| name)
            };
            let mut line = format!(
                "clock {} | {} | resyncs {}",
                clock_text(&state.clock),
                match locked(&state.clock) {
                    true => "locked",
                    false => "not locked",
                },
                state.resyncs
            );
            for (id, feed) in &state.feeds {
                line += &match feed {
                    FeedState::Receiving {
                        packets,
                        lost,
                        late,
                        ..
                    } => format!(
                        " | feed {}: {packets} packets, lost {lost}, late {late}",
                        feed_name(*id)
                    ),
                    FeedState::Silent(why) => {
                        format!(" | feed {}: silent ({why:?})", feed_name(*id))
                    }
                    other => format!(" | feed {}: {other:?}", feed_name(*id)),
                };
            }
            for (id, send) in &state.sends {
                line += &format!(" | send {}: {} packets", send_name(*id), send.packets);
                match &send.waiting {
                    Some(Waiting::NoClock) => line += " (no clock for sends on this policy)",
                    Some(Waiting::Withdrawal { of, .. }) => {
                        line += &format!(" (waiting for the removed send \"{of}\" to be withdrawn)")
                    }
                    Some(Waiting::Failed(error)) => line += &format!(" ({error})"),
                    Some(other) => line += &format!(" ({other:?})"),
                    None => {}
                }
            }
            if state.waiting_for_card {
                line += " | waiting for the card";
            }
            if let Some(stopped) = &state.stopped {
                line += &format!(" | stopped: {stopped:?}");
            }
            line
        }

        /// Adds send C on outputs 9-10 and times the card's grow: from the
        /// request to the card attached again with the outputs, and to
        /// `add_send` returning; and who owned the card meanwhile, read from
        /// its memory every 10 ms (afresh each time).
        fn grow_c(&mut self) -> Result<(), String> {
            let pid = std::process::id();
            let before = self.bridge.channels();
            self.say(format!(
                "growing: adding send C from outputs 9,10 on a card of {} in, {} out",
                before.0, before.1
            ));
            let done = AtomicBool::new(false);
            let bridge = &self.bridge;
            let asked = Instant::now();
            let (added, returned, seen) = std::thread::scope(|scope| {
                let watcher = scope.spawn(|| watch_grow(bridge, &done, asked, pid));
                let added = bridge.add_send(SendSpec::new("Live Patch C", vec![8, 9]));
                let returned = asked.elapsed();
                // Watched a little longer, to see it bridging again.
                std::thread::sleep(Duration::from_millis(1_500));
                done.store(true, Ordering::Relaxed);
                (added, returned, watcher.join().unwrap_or_default())
            });
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let stale = seen
                .stale_from
                .map_or("never".into(), |d| format!("{:.0} ms", ms(d)));
            let attached = seen
                .attached_at
                .map_or("not seen".into(), |d| format!("{:.0} ms", ms(d)));
            let owner = match (&seen.owner_not_ours, seen.unreadable) {
                (None, 0) => format!("this process throughout ({} reads)", seen.reads),
                (None, n) => format!(
                    "this process at every read that worked ({} of {}; {n} could not attach)",
                    seen.reads - n,
                    seen.reads
                ),
                (Some((at, owner)), _) => {
                    format!(
                        "NOT kept: {owner} at {:.0} ms ({} reads)",
                        ms(*at),
                        seen.reads
                    )
                }
            };
            self.say(format!(
                "grow: card waiting from {stale}, attached again with the outputs at {attached}, \
                 add_send returned at {:.0} ms; owner {owner}; longest read gap {:.0} ms",
                ms(returned),
                ms(seen.longest_gap)
            ));
            let id = added.map_err(|e| format!("send C: {e}"))?;
            self.sends.push(("C", id));
            if let Some(stream) = self.bridge.send_description(id) {
                self.heard.listen("C", &stream);
            }
            let (i, o) = self.bridge.channels();
            self.say(format!(
                "added send C from outputs 9,10; the card is {i} in, {o} out"
            ));
            Ok(())
        }

        fn act(&mut self, action: Action) -> Result<(), String> {
            match action {
                Action::AddB => {
                    let b = self.add_send("B", vec![2, 3])?;
                    self.add_feed("B", b, 2)
                }
                Action::RemoveFeedB => self.remove_feed("B"),
                Action::RemoveSendB => self.remove_send("B"),
                Action::AddD => self.add_send("D", vec![1, 0]).map(drop),
                Action::RemoveD => self.remove_send("D"),
                Action::GrowC => self.grow_c(),
                Action::RemoveC => self.remove_send("C"),
            }
        }
    }

    /// What the grow's watcher saw, as times from the request.
    #[derive(Default)]
    struct Seen {
        stale_from: Option<Duration>,
        attached_at: Option<Duration>,
        /// The first read that found the card owned by another process or
        /// by none, and what it found.
        owner_not_ours: Option<(Duration, String)>,
        reads: u64,
        unreadable: u64,
        longest_gap: Duration,
    }

    fn watch_grow(bridge: &MacBridge, done: &AtomicBool, asked: Instant, pid: u32) -> Seen {
        let mut seen = Seen::default();
        let mut last = Instant::now();
        while !done.load(Ordering::Relaxed) {
            let at = asked.elapsed();
            if seen.stale_from.is_none() && bridge.state().waiting_for_card {
                seen.stale_from = Some(at);
            }
            if seen.attached_at.is_none() && bridge.channels().1 >= 10 {
                seen.attached_at = Some(at);
            }
            seen.reads += 1;
            match Card::watch() {
                Ok(card) => match card.status().owner {
                    Some(owner) if owner == pid => {}
                    other if seen.owner_not_ours.is_none() => {
                        let what = other.map_or("no owner".into(), |p| format!("process {p}"));
                        seen.owner_not_ours = Some((at, what));
                    }
                    _ => {}
                },
                Err(_) => seen.unreadable += 1,
            }
            seen.longest_gap = seen.longest_gap.max(last.elapsed());
            last = Instant::now();
            std::thread::sleep(Duration::from_millis(10));
        }
        seen
    }

    fn locked(clock: &ClockState) -> bool {
        matches!(
            clock,
            ClockState::Ptp { .. } | ClockState::Stream { .. } | ClockState::Mac
        )
    }

    fn clock_text(clock: &ClockState) -> String {
        match clock {
            ClockState::None => "none".into(),
            ClockState::Settling {
                clock, for_ns, why, ..
            } => {
                let mut text = format!("settling on {clock:?} for {:.1} s", *for_ns as f64 / 1e9);
                if let Some(why) = why {
                    text += &format!(" ({why:?})");
                }
                text
            }
            ClockState::Ptp {
                grandmaster,
                jitter_ns,
                ..
            } => format!("PTP from {grandmaster}, jitter {:.1} us", jitter_ns / 1e3),
            ClockState::Stream { feed, .. } => format!("the stream of feed {}", feed.get()),
            ClockState::Mac => "this Mac".into(),
            ClockState::Held => "held".into(),
            other => format!("{other:?}"),
        }
    }

    /// A told, without its streams' descriptions (their addresses).
    fn told_text(told: &Told) -> String {
        match told {
            Told::Silent {
                name,
                range,
                silence,
                ..
            } => format!(
                "{name} silent on inputs {}-{}: {silence:?}",
                range.first,
                range.first + range.size - 1
            ),
            Told::Receiving {
                stream,
                range,
                as_clock,
                ..
            } => format!(
                "receiving {:?} onto inputs {}-{}{}",
                stream.name,
                range.first,
                range.first + range.size - 1,
                if *as_clock { " (as the clock)" } else { "" }
            ),
            Told::TookPtp { has_sends, .. } => {
                format!("PTP took the card's clock (sends to reopen: {has_sends})")
            }
            other => format!("{other:?}"),
        }
    }

    pub fn run() -> Result<(), String> {
        let args = args()?;
        let mut owned = MacBridge::own().map_err(|e| e.to_string())?;
        let (inputs, outputs) = owned.channels();
        if inputs < 4 || outputs < 4 {
            let want = (inputs.max(4) as u32, outputs.max(4) as u32);
            owned
                .set_channels(want.0, want.1)
                .map_err(|e| e.to_string())?;
        }
        let (inputs, outputs) = owned.channels();
        let start = Instant::now();
        eprintln!(
            "{} owning the card: {inputs} in, {outputs} out",
            stamp(start)
        );
        let policy = ClockPolicy::ptp_or_mac(Some(1));
        let mut config = BridgeConfig::new(
            args.interface,
            policy,
            Capacity::new(8, 8).map_err(|e| e.to_string())?,
        );
        config.domain = args.domain;
        let bridge = owned.start(config).map_err(|e| e.to_string())?;
        let mut run = Run {
            bridge,
            start,
            sends: Vec::new(),
            loops: Vec::new(),
            heard: Heard::new(args.interface),
        };
        run.say(format!(
            "bridge started on {:?}, domain {}",
            run.bridge.started_on(),
            args.domain
        ));
        let a = run.add_send("A", vec![0, 1])?;
        run.add_feed("A", a, 0)?;

        let plan = schedule(args.grow_at);
        let mut next = plan.iter().peekable();
        let mut next_status = 1u64;
        let end = Duration::from_secs(args.seconds);
        let mut result = Ok(());
        while run.start.elapsed() < end {
            run.say_events();
            run.heard.take();
            if let Err(error) = run.follow_sends() {
                result = Err(error);
                break;
            }
            let now = run.start.elapsed();
            while let Some((at, action)) = next.peek() {
                if now < Duration::from_secs(*at) {
                    break;
                }
                if let Err(error) = run.act(*action) {
                    run.say(format!("{action:?} failed: {error}"));
                }
                next.next();
            }
            if now >= Duration::from_secs(next_status) {
                next_status = now.as_secs() + 1;
                let state = run.bridge.state();
                let heard = run.heard.line();
                run.say(run.status_line(&state) + &heard);
                if state.stopped.is_some() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        run.say_events();
        let stopped = run.bridge.stop().map_err(|e| e.to_string());
        eprintln!(
            "{} stopped: sends withdrawn, streams left, card released",
            stamp(start)
        );
        result.and(stopped)
    }
}
