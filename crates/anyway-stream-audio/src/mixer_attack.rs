// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Random orders against a slow model of what is to be heard.
//!
//! Every run takes a few seconds: `ATTACK_CASES` (a number of seeds for each
//! test) and `ATTACK_SEED` (where they start) make a long one, say
//! `ATTACK_CASES=100000 cargo test -p anyway-stream-audio --lib attack`.
use super::*;
use std::collections::HashMap;
use std::sync::mpsc::sync_channel;

use anyway_stream::anchor::AnchorWriter;
use anyway_stream::ring::{ring, RingWriter};
use anyway_stream::sleep::SleepMonitor;
use anyway_stream::stream_clock::SharedStreamClock;

/// How many seeds each random test goes through unless `ATTACK_CASES` says
/// (about 2 s for the mixing alone, about 4 s for the whole of render).
const MIX_CASES: u64 = 20;
const RENDER_CASES: u64 = 3;

const PTP: i64 = 1_797_000_000_000_000_000;

struct Rng(u64);
impl Rng {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % below
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.next(n) == 0
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn g(k: usize, n: usize) -> f64 {
    if k >= n {
        return 1.0;
    }
    0.5 - 0.5 * (std::f64::consts::PI * (k as f64 + 0.5) / n as f64).cos()
}

/// One feed as the model knows it: only what happened to it, by frame.
struct M {
    id: u32,
    map: Vec<Option<u16>>,
    start: Option<usize>,
    /// Frames it has been audible since its start (its fade in).
    up: usize,
    /// Once removed: frames of fade out left.
    down: Option<usize>,
    was_audible: bool,
    /// Outputs whose change to a later feed is its fade there: one that began
    /// in the very block in which this one, in full, was removed.
    given: Vec<bool>,
}

/// The model: heard(output, t) = sum over feeds of audio * own fade * product
/// over later-added feeds that took that output of (1 - g(t - start)).
/// A feed is never heard where a later one had started by the time it did.
struct Model {
    n: usize,
    at: usize,
    feeds: Vec<M>,
    peak: f64,
}

impl Model {
    fn lost_at_start(&self, i: usize, o: usize) -> bool {
        let start = self.feeds[i].start.unwrap();
        self.feeds[i + 1..]
            .iter()
            .any(|f| f.map[o].is_some() && f.start.is_some_and(|s| s <= start))
    }
    fn remove(&mut self, id: u32) {
        if let Some(f) = self.feeds.iter_mut().find(|f| f.id == id) {
            if f.down.is_none() {
                f.down = Some(if f.was_audible { f.up.min(self.n) } else { 0 });
            }
        }
    }
    /// `audio`: per feed id, (audible, samples, channels). Returns the block.
    fn block(
        &mut self,
        frames: usize,
        outputs: usize,
        starts: &[u32],
        audio: &HashMap<u32, (Vec<f32>, usize)>,
    ) -> Vec<f64> {
        for f in &mut self.feeds {
            if starts.contains(&f.id) {
                assert!(f.start.is_none());
                f.start = Some(self.at);
            }
        }
        for j in 0..self.feeds.len() {
            if !starts.contains(&self.feeds[j].id) || self.feeds[j].down.is_some() {
                continue;
            }
            for o in 0..outputs {
                let later = &self.feeds[j + 1..];
                let taken = later
                    .iter()
                    .any(|f| f.map[o].is_some() && f.start.is_some_and(|s| s < self.at));
                if self.feeds[j].map[o].is_none() || taken {
                    continue;
                }
                for f in &mut self.feeds[..j] {
                    f.given[o] |= f.down == Some(self.n);
                }
            }
        }
        let mut out = vec![0.0; frames * outputs];
        // Own gains by frame first.
        let mut own: Vec<Vec<f64>> = Vec::new();
        for f in &mut self.feeds {
            let audible = audio.contains_key(&f.id) && f.start.is_some();
            let mut v = vec![0.0; frames];
            if audible {
                for x in &mut v {
                    match &mut f.down {
                        None => {
                            *x = g(f.up, self.n);
                            f.up += 1;
                        }
                        Some(0) => {}
                        Some(d) => {
                            *d -= 1;
                            *x = g(*d, self.n);
                        }
                    }
                }
            } else if let Some(d) = &mut f.down {
                *d = 0;
            }
            f.was_audible = audible;
            own.push(v);
        }
        for o in 0..outputs {
            let mut left = vec![1.0f64; frames];
            for i in (0..self.feeds.len()).rev() {
                let f = &self.feeds[i];
                let (Some(c), Some(start)) = (f.map[o], f.start) else {
                    continue;
                };
                if self.lost_at_start(i, o) {
                    continue;
                }
                if let Some((samples, channels)) = audio.get(&f.id) {
                    for t in 0..frames {
                        let s = f64::from(samples[t * channels + usize::from(c)]);
                        let given = f.given[o] && own[i][t] > 0.0;
                        let own = if given { 1.0 } else { own[i][t] };
                        out[t * outputs + o] += s * own * left[t];
                    }
                }
                for (t, l) in left.iter_mut().enumerate() {
                    *l *= 1.0 - g(self.at + t - start, self.n);
                }
            }
        }
        self.at += frames;
        out
    }
    fn gone_by(&self, id: u32) -> bool {
        // Faded out and what it took is taken.
        // Pruned: dead, whatever still waits for room in the retired queue.
        let Some(f) = self.feeds.iter().find(|f| f.id == id) else {
            return true;
        };
        f.down == Some(0) && f.start.is_none_or(|s| self.at >= s + self.n)
    }
    /// Feeds long dead that hold nothing any more need not be gone over.
    fn prune(&mut self) {
        if self.feeds.len() < 90 {
            return;
        }
        // Only a prefix may go: what it could have taken is behind it.
        let dead = self
            .feeds
            .iter()
            .take_while(|f| f.down == Some(0) && f.start.is_none_or(|s| self.at >= s + self.n))
            .count();
        self.feeds.drain(..dead);
    }
}

fn block_size(r: &mut Rng, kind: u64) -> usize {
    match kind {
        0 => 1 + r.next(8) as usize,
        1 => 1 + r.next(300) as usize,
        2 => [32, 64, 128, 256, 512, 1024][r.next(6) as usize],
        3 => 4096,
        _ => 1 + r.next(4096) as usize,
    }
}

const RATES: [u32; 7] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 8_000];

/// The mixing alone: starts, silences, additions and removals at random.
#[test]
fn mix_against_the_model() {
    let most = env("ATTACK_CASES", MIX_CASES);
    let seed0 = env("ATTACK_SEED", 1);
    let (mut cases, mut events, mut worst, mut deepest) = (0u64, 0u64, 0.0f64, 0);
    while cases < most {
        let seed = seed0.wrapping_mul(1_000_003).wrapping_add(cases);
        cases += 1;
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        for _ in 0..4 {
            r.next(2);
        }
        let rate = RATES[r.next(7) as usize];
        let n = (rate * 5 / 1000) as usize;
        let outputs = 1 + r.next(5) as usize;
        let (_tx, rx) = sync_channel(1);
        let (rtx, retired) = sync_channel(1 + r.next(6) as usize);
        let mut mixer = Mixer::new(outputs, rate, rx, rtx);
        let mut model = Model {
            n,
            at: 0,
            feeds: vec![],
            peak: 0.0,
        };
        let kind = r.next(5);
        let busy = 1 + r.next(12);
        let silences = [0, 5, 40][r.next(3) as usize];
        let mut quiet: HashMap<u32, bool> = HashMap::new();
        let mut id = 0u32;
        let blocks = if kind >= 3 { 25 } else { 150 };
        for block in 0..blocks {
            mixer.send_retired();
            let frames = block_size(&mut r, kind);
            let ending = block > blocks - 8;
            for _ in 0..3 {
                if !ending && r.one_in(busy) && mixer.retiring.len() < mixer.retiring.capacity() {
                    let live: Vec<u32> = mixer.feeds.iter().map(|f| f.id.unwrap().0).collect();
                    if (r.one_in(2) || mixer.feeds.len() > 12) && !live.is_empty() {
                        let which = live[r.next(live.len() as u64) as usize];
                        mixer.remove(FeedId(which));
                        model.remove(which);
                        let there = mixer.feeds.iter().any(|f| f.id == Some(FeedId(which)));
                        assert_eq!(!there, model.gone_by(which), "seed {seed}: gone at once");
                    } else if mixer.feeds.len() < 14 {
                        let map: Vec<Option<u16>> =
                            (0..outputs).map(|_| (!r.one_in(3)).then_some(0)).collect();
                        let (_, reader) = ring(1, 64);
                        let clock = Arc::new(SharedStreamClock::new());
                        let media = MediaClock {
                            sample_rate: rate,
                            offset: 0,
                        };
                        let c = FeedConfig::new(
                            reader,
                            clock,
                            media,
                            LinkOffset::fixed(rate, 100),
                            1,
                            map.clone(),
                        );
                        mixer.add(FeedId(id), feed_state(c, rate, outputs).unwrap());
                        model.feeds.push(M {
                            id,
                            map,
                            start: None,
                            up: 0,
                            down: None,
                            was_audible: false,
                            given: vec![false; outputs],
                        });
                        id += 1;
                    }
                    events += 1;
                }
            }
            deepest = deepest.max(mixer.feeds.len());
            let (mut starts, mut audio) = (vec![], HashMap::new());
            let mut peak = 0.0f32;
            for f in &mut mixer.feeds {
                let fid = f.id.unwrap().0;
                let q = quiet.entry(fid).or_insert(false);
                if silences > 0 && r.one_in(silences) {
                    *q = !*q;
                }
                f.sounding = !*q;
                if f.sounding && !f.started && r.one_in(3) {
                    f.started = true;
                    f.just_started = true;
                    starts.push(fid);
                }
                // Stale, loud and wrong where silent.
                f.scratch = (0..frames)
                    .map(|_| {
                        if *q {
                            99.0
                        } else {
                            r.next(2001) as f32 / 1000.0 - 1.0
                        }
                    })
                    .collect();
                if fid % 3 == 0 && !*q {
                    f.scratch.fill(1.0);
                }
                if f.sounding {
                    if !f.started {
                        f.scratch.fill(77.0);
                    }
                    audio.insert(fid, (f.scratch.clone(), 1));
                    if f.started {
                        peak = f.scratch.iter().fold(peak, |p, s| p.max(s.abs()));
                    }
                }
            }
            let expected = model.block(frames, outputs, &starts, &audio);
            let mut data = vec![0.0f32; frames * outputs];
            mixer.mix(&mut data);
            for (i, (a, b)) in data.iter().zip(&expected).enumerate() {
                let e = (f64::from(*a) - b).abs();
                worst = worst.max(e);
                assert!(
                    e < 5e-6,
                    "seed {seed} rate {rate} block {block} at {i}: {a} not {b}"
                );
                assert!(a.abs() <= peak + 2e-6, "seed {seed} swell {a} over {peak}");
            }
            for m in &model.feeds {
                let there = mixer.feeds.iter().any(|f| f.id == Some(FeedId(m.id)));
                if m.down.is_some() && mixer.retiring.len() < mixer.retiring.capacity() {
                    assert_eq!(there, !model.gone_by(m.id), "seed {seed}: {} there", m.id);
                }
            }
            model.prune();
            if r.one_in(3) {
                while retired.try_recv().is_ok() {}
            }
        }
    }
    println!("mix: {cases} cases, {events} events, worst {worst:e}, most feeds {deepest}");
}

struct Src {
    writer: RingWriter,
    anchor: Option<AnchorWriter>,
    next: i64,
    channels: usize,
}

/// The whole of render, through its channel, with real playouts, holds,
/// interfaces away and sleeps; the model is given only what each played.
#[test]
fn render_against_the_model() {
    let most = env("ATTACK_CASES", RENDER_CASES);
    let seed0 = env("ATTACK_SEED", 1);
    let (mut cases, mut events, mut starts_n, mut worst) = (0u64, 0u64, 0u64, 0.0f64);
    let (mut close, mut slowest_go, mut quick) = (0u64, 0.0f64, 0u64);
    let mut began_at_once = 0u64;
    while cases < most {
        let seed = seed0.wrapping_mul(7_000_003).wrapping_add(cases);
        cases += 1;
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        for _ in 0..4 {
            r.next(2);
        }
        let rate = RATES[r.next(6) as usize];
        let n = (rate * 5 / 1000) as usize;
        let stream_rate = if r.one_in(2) {
            rate
        } else {
            RATES[r.next(4) as usize]
        };
        let media = MediaClock {
            sample_rate: stream_rate,
            offset: 0,
        };
        let outputs = 1 + r.next(4) as usize;
        let (tx, rx) = sync_channel(128);
        let (rtx, retired) = sync_channel(1 + r.next(8) as usize);
        let mut mixer = Mixer::new(outputs, rate, rx, rtx);
        let clock = Arc::new(SharedStreamClock::new());
        clock.publish(Some(ClockModel::fixed(0, PTP)));
        let sleeps: &'static SleepMonitor = Box::leak(Box::new(SleepMonitor::new()));
        sleeps.poll();
        let mut model = Model {
            n,
            at: 0,
            feeds: vec![],
            peak: 0.0,
        };
        let mut srcs: HashMap<u32, Src> = HashMap::new();
        let mut removed: HashMap<u32, usize> = HashMap::new();
        let mut started: HashMap<u32, usize> = HashMap::new();
        let mut kept: Vec<Box<FeedState>> = vec![];
        let kind = 1 + r.next(4);
        // A card with one buffer size, known to the mixer after 200 ms: half
        // of the runs. What feeds are given then also began before them.
        let steady = r
            .one_in(2)
            .then(|| block_size(&mut r, 1 + kind % 2).max(16));
        let (mut at_once, mut joined) = (0u64, HashMap::new());
        let trouble = [0, 10, 60][r.next(3) as usize];
        let mut id = 0u32;
        let total = rate as usize * 3 / 2;
        let mut burst = 0;
        let mut data = vec![];
        while model.at < total {
            let frames = steady.unwrap_or_else(|| block_size(&mut r, kind));
            let now_ns = (model.at as i64) * 1_000_000_000 / i64::from(rate);
            let now = media.frame(PTP + now_ns);
            if burst == 0 && r.one_in(1 + (rate as u64 / 25) / frames as u64) {
                burst = 1 + r.next(5);
            }
            let mut acts = 0;
            while burst > 0 && acts < 3 && !r.one_in(3) {
                burst -= 1;
                acts += 1;
                events += 1;
                let live: Vec<u32> = srcs
                    .keys()
                    .copied()
                    .filter(|i| !removed.contains_key(i))
                    .collect();
                if (r.one_in(2) || live.len() > 20) && !live.is_empty() {
                    let mut live = live;
                    live.sort_unstable();
                    let which = live[r.next(live.len() as u64) as usize];
                    tx.try_send(MixerCommand::Remove(FeedId(which))).unwrap();
                    model.remove(which);
                    removed.insert(which, model.at);
                    if r.one_in(3) {
                        tx.try_send(MixerCommand::Remove(FeedId(which))).unwrap();
                    }
                } else {
                    let channels = 1 + r.next(3) as usize;
                    let map: Vec<Option<u16>> = (0..outputs)
                        .map(|_| (!r.one_in(4)).then(|| r.next(channels as u64) as u16))
                        .collect();
                    let (writer, reader) = ring(channels, stream_rate as usize);
                    let offset = stream_rate / 20 + stream_rate / 100 * r.next(3) as u32;
                    let c = FeedConfig::new(
                        reader,
                        clock.clone(),
                        media,
                        LinkOffset::fixed(stream_rate, offset),
                        channels,
                        map.clone(),
                    );
                    let mut feed = feed_state(c, rate, outputs).unwrap();
                    let anchor = r.one_in(2).then(|| {
                        let a = AnchorWriter::watching(0, &sleeps.cursor());
                        feed.anchor_to(a.reader());
                        a
                    });
                    // The model reads what the playout made: its own channels.
                    let map = feed.map.clone();
                    tx.try_send(MixerCommand::Add(FeedId(id), feed)).unwrap();
                    joined.insert(id, model.at);
                    let received = r.next(i64::from(stream_rate) as u64) as i64;
                    let late = if steady.is_some() && !r.one_in(4) {
                        -received
                    } else if r.one_in(3) {
                        r.next(stream_rate as u64 / 4) as i64
                    } else {
                        0
                    };
                    srcs.insert(
                        id,
                        Src {
                            writer,
                            anchor,
                            next: now + late,
                            channels,
                        },
                    );
                    model.feeds.push(M {
                        id,
                        map,
                        start: None,
                        up: 0,
                        down: None,
                        was_audible: false,
                        given: vec![false; outputs],
                    });
                    id += 1;
                }
            }
            #[cfg(feature = "test-hooks")]
            if trouble > 0 && r.one_in(trouble * 40) {
                sleeps.fake_sleep_for_test(2_000_000_000);
            }
            let mut ids: Vec<u32> = srcs.keys().copied().collect();
            ids.sort_unstable();
            for i in ids {
                let s = srcs.get_mut(&i).unwrap();
                if trouble > 0 && r.one_in(trouble) {
                    if let Some(a) = &mut s.anchor {
                        match r.next(6) {
                            0 => a.hold(0),
                            1 | 2 => a.reanchor(0),
                            3 => a.set_away(true),
                            4 => a.set_away(false),
                            _ => a.checked(sleeps.sleeps()),
                        }
                    }
                }
                if now > s.next {
                    let len = (now - s.next) as usize * s.channels;
                    let loud = i % 2 == 0;
                    let samples: Vec<f32> = (0..len)
                        .map(|_| {
                            if loud {
                                0.9
                            } else {
                                r.next(1801) as f32 / 1000.0 - 0.9
                            }
                        })
                        .collect();
                    // Now and then a packet is lost.
                    if !r.one_in(200) {
                        s.writer.put(media.timestamp(s.next), &samples);
                    }
                    s.next = now;
                }
            }
            data.resize(frames * outputs, 0.0);
            data.fill(5.0);
            mixer.render(&mut data, now_ns + 5_000_000, 5_000_000);
            while let Ok(f) = retired.try_recv() {
                kept.push(f);
            }
            let (mut starts, mut audio) = (vec![], HashMap::new());
            let mut peak = 0.0f32;
            for f in mixer.feeds.iter().chain(&mixer.retiring).chain(&kept) {
                let fid = f.id.unwrap().0;
                let Some(m) = model.feeds.iter().find(|m| m.id == fid) else {
                    continue;
                };
                // Played in this block: here still, or let go at its end.
                let played = m.down != Some(0)
                    || mixer.feeds.iter().any(|x| x.id == f.id)
                    || f.last_block == Some((now_ns + 5_000_000, frames));
                if !played || f.last_block != Some((now_ns + 5_000_000, frames)) {
                    continue;
                }
                if f.started && !started.contains_key(&fid) {
                    let at = model.at;
                    if started.values().any(|s| at - s < n) {
                        close += 1;
                    }
                    started.insert(fid, model.at);
                    at_once += u64::from(joined.get(&fid) == Some(&at));
                    starts.push(fid);
                    starts_n += 1;
                }
                if f.sounding && f.started {
                    assert_eq!(f.scratch.len(), frames * f.stream_channels);
                    peak = f.scratch.iter().fold(peak, |p, s| p.max(s.abs()));
                    audio.insert(fid, (f.scratch.clone(), f.stream_channels));
                }
            }
            let expected = model.block(frames, outputs, &starts, &audio);
            for (i, (a, b)) in data.iter().zip(&expected).enumerate() {
                let e = (f64::from(*a) - b).abs();
                worst = worst.max(e);
                assert!(
                    e < 5e-6,
                    "seed {seed} rate {rate}/{stream_rate} frame {} +{i}: {a} not {b}",
                    model.at
                );
                assert!(a.abs() <= peak + 2e-6, "seed {seed} swell {a} over {peak}");
            }
            let mut over = vec![];
            for (which, at) in &removed {
                let there = mixer.feeds.iter().any(|f| f.id == Some(FeedId(*which)));
                let blocked = mixer.retiring.len() == mixer.retiring.capacity();
                assert_eq!(
                    there && !blocked,
                    !model.gone_by(*which) && !blocked,
                    "seed {seed}: {which}"
                );
                if !there {
                    slowest_go = slowest_go.max(
                        (model.at - at) as f64 / rate as f64 * 1e3
                            - frames as f64 / rate as f64 * 1e3,
                    );
                    if model.at - at <= frames {
                        quick += 1;
                    }
                    over.push(*which);
                }
            }
            for which in over {
                srcs.remove(&which);
                removed.remove(&which);
            }
            kept.clear();
            if model.feeds.iter().any(|m| m.down == Some(0)) {
                model.prune();
            }
        }
        model.peak = 0.0;
        began_at_once += at_once;
    }
    println!("render: {cases} cases, {events} events, {starts_n} starts ({began_at_once} in the feed's first block, {close} within a fade of another), worst {worst:e}, gone at most {slowest_go:.2} ms + a block, {quick} in their block");
}

/// What the mixing of 64 feeds costs: steady, and all taking over at once.
/// It measures and says; it takes 45 s, so it runs on request:
/// `cargo test -p anyway-stream-audio --lib cost_of_64 -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement that takes 45 s"]
fn cost_of_64() {
    for (rate, frames, outputs) in [
        (48_000u32, 64usize, 2usize),
        (48_000, 240, 2),
        (48_000, 240, 64),
        (192_000, 960, 64),
        (192_000, 4096, 64),
    ] {
        for mode in [
            "steady",
            "all start at once",
            "staggered by one block",
            "all removed",
        ] {
            let (mut best, mut most) = (f64::MAX, 0.0f64);
            for _ in 0..15 {
                let (_tx, rx) = sync_channel(1);
                let (rtx, _retired) = sync_channel(64);
                let mut mixer = Mixer::new(outputs, rate, rx, rtx);
                for id in 0..64 {
                    let (_, reader) = ring(1, 64);
                    let media = MediaClock {
                        sample_rate: rate,
                        offset: 0,
                    };
                    let c = FeedConfig::new(
                        reader,
                        Arc::new(SharedStreamClock::new()),
                        media,
                        LinkOffset::fixed(rate, 100),
                        1,
                        vec![Some(0); outputs],
                    );
                    let mut f = feed_state(c, rate, outputs).unwrap();
                    f.scratch = vec![0.1; frames];
                    f.sounding = true;
                    f.started = true;
                    f.level = f.fade.len();
                    match mode {
                        "steady" => {}
                        "all removed" => f.removing = true,
                        "all start at once" => {
                            f.level = 0;
                            f.just_started = true;
                        }
                        _ => {
                            f.level = 1;
                            f.taking = true;
                            f.taken_frames = 1;
                        }
                    }
                    mixer.add(FeedId(id), f);
                }
                let mut data = vec![0.0f32; frames * outputs];
                let t = std::time::Instant::now();
                mixer.mix(&mut data);
                let us = t.elapsed().as_secs_f64() * 1e6;
                std::hint::black_box(&data);
                best = best.min(us);
                most = most.max(us);
            }
            let block = frames as f64 / rate as f64 * 1e6;
            println!("{rate} {frames}x{outputs} {mode}: {best:.1} us best, {most:.1} most, of {block:.0} us ({:.1} %)", best / block * 100.0);
        }
    }
}
