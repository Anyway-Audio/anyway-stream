// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The audio callback asks for no memory: once a mixer is built, rendering
//! blocks, including taking in a feed and retiring one, and counting what
//! it played and logging its runs of silence, neither allocates nor frees;
//! nor does the guard every block passes through on its way to the card,
//! nor the measuring of its levels, watched or not.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;

use anyway_stream::clock::{ClockModel, ClockSource, MediaClock};
use anyway_stream::delivery::SilenceCause;
use anyway_stream::levels::Levels;
use anyway_stream::output_guard::{GuardCounters, OutputLimit};
use anyway_stream::playout::LinkOffset;
use anyway_stream::ring::ring;
use anyway_stream::stream_clock::SharedStreamClock;
use anyway_stream_audio::{
    feed_state, FeedConfig, FeedId, FeedSet, FeedStart, Mixer, MixerCommand,
};

thread_local! {
    /// Whether this thread is being counted, and its own counts of
    /// allocations and frees: the tests run on threads of their own at
    /// once, and one test's allocations must not land in another's count.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static FREES: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

/// Adds one to `count` if this thread is being counted. Never allocates:
/// the cells need no initialising, and a thread being torn down is not
/// counted.
fn count(count: &'static std::thread::LocalKey<Cell<usize>>) {
    if COUNTING.try_with(Cell::get).unwrap_or(false) {
        let _ = count.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every call is passed on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(&FREES);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(&ALLOCATIONS);
        count(&FREES);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations and frees made by `work` on this thread.
fn counted(work: impl FnOnce()) -> (usize, usize) {
    let (allocations, frees) = (ALLOCATIONS.with(Cell::get), FREES.with(Cell::get));
    COUNTING.with(|c| c.set(true));
    work();
    COUNTING.with(|c| c.set(false));
    (
        ALLOCATIONS.with(Cell::get) - allocations,
        FREES.with(Cell::get) - frees,
    )
}

fn feed() -> FeedConfig {
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 1_797_000_000_000_000_000)));
    let (_writer, reader) = ring(1, 48_000);
    FeedConfig::new(
        reader,
        clock,
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        LinkOffset::fixed(48_000, 2400),
        1,
        vec![Some(0), Some(0)],
    )
}

#[test]
fn render_allocates_nothing() {
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let mut data = vec![0.0f32; 480 * 2];

    let (first, second) = (FeedId(0), FeedId(1));
    for id in [first, second] {
        let state = feed_state(feed(), 48_000, 2).unwrap();
        commands.try_send(MixerCommand::Add(id, state)).unwrap();
    }
    // One block takes both feeds in, so that the Remove below is for a
    // feed the mixer already holds.
    mixer.render(&mut data, 5_000_000, 5_000_000);
    commands.try_send(MixerCommand::Remove(first)).unwrap();
    let state = feed_state(feed(), 48_000, 2).unwrap();
    commands
        .try_send(MixerCommand::Add(FeedId(2), state))
        .unwrap();

    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );
    let made = counted(|| {
        for block in 0..200i64 {
            mixer.render(&mut data, 5_000_000 + block * 10_000_000, 5_000_000);
        }
    });

    assert_eq!(made, (0, 0), "render allocated or freed memory");
    // The removal really happened inside the counted blocks.
    assert!(retired.try_recv().is_ok(), "no feed was retired");
}

/// Feeds that sound, each taking the outputs over from the one before within
/// its fade, one of them removed within its own: nor do the fades.
#[test]
fn a_changeover_allocates_nothing() {
    const PTP_START: i64 = 1_797_000_000_000_000_000;
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let mut writers = Vec::new();
    // Blocks of 1 ms: the second and third start 2 ms apart.
    let mut data = vec![0.0f32; 48 * 2];
    let mut heard = Vec::new();
    for block in 0..1_000i64 {
        if let Some(id) = [0, 500, 502].iter().position(|at| *at == block) {
            let clock = Arc::new(SharedStreamClock::new());
            clock.publish(Some(ClockModel::fixed(0, PTP_START)));
            let (writer, reader) = ring(1, 48_000);
            writers.push((writer, [0.5f32, 0.25, 0.125][id]));
            let link_offset = LinkOffset::fixed(48_000, 2400);
            let map = vec![Some(0), Some(0)];
            let config = FeedConfig::new(reader, clock, media, link_offset, 1, map);
            let state = feed_state(config, 48_000, 2).unwrap();
            let add = MixerCommand::Add(FeedId(id as u32), state);
            commands.try_send(add).unwrap();
        }
        let now = PTP_START + block * 1_000_000;
        for (writer, level) in &mut writers {
            writer.put(media.timestamp(media.frame(now)), &[*level; 48]);
        }
        // The second goes once it is heard, in the middle of its fade.
        if heard.last().is_some_and(|s| *s < 0.499) && heard.contains(&0.5) {
            let _ = commands.try_send(MixerCommand::Remove(FeedId(1)));
        }
        let made = counted(|| mixer.render(&mut data, block * 1_000_000 + 5_000_000, 5_000_000));
        assert_eq!(made, (0, 0), "render allocated or freed in block {block}");
        heard.push(data[94]);
    }
    assert!(heard.contains(&0.5), "the first feed was not heard");
    assert!((heard[999] - 0.125).abs() < 1e-6, "nor the third");
    let gone = retired.try_recv().expect("the second was not retired");
    assert_eq!(gone.id(), Some(FeedId(1)));
}

/// A clock that says it is timed from the stream's packets when told, as
/// a receive's does once retimed.
struct Retimable {
    clock: SharedStreamClock,
    stream_timed: AtomicBool,
}

impl ClockSource for Retimable {
    fn clock(&self) -> Option<ClockModel> {
        self.clock.clock()
    }

    fn try_clock(&self) -> Option<Option<ClockModel>> {
        self.clock.try_clock()
    }

    fn stream_timed(&self) -> Option<bool> {
        Some(self.stream_timed.load(Ordering::Relaxed))
    }
}

/// A feed retimed from PTP to its own packets and back, its offset
/// following each time (and the playout restarted for the raise), asks
/// for no memory.
#[test]
fn following_a_retime_allocates_nothing() {
    let clock = Arc::new(Retimable {
        clock: SharedStreamClock::new(),
        stream_timed: AtomicBool::new(false),
    });
    clock
        .clock
        .publish(Some(ClockModel::fixed(0, 1_797_000_000_000_000_000)));
    let (_writer, reader) = ring(1, 48_000);
    let config = FeedConfig::new(
        reader,
        clock.clone(),
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        LinkOffset::automatic(48_000, 480),
        1,
        vec![Some(0), Some(0)],
    );
    let (commands, command_rx) = sync_channel(4);
    let (retired_tx, _retired) = sync_channel(4);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let state = feed_state(config, 48_000, 2).unwrap();
    let stats = state.stats();
    commands
        .try_send(MixerCommand::Add(FeedId(0), state))
        .unwrap();
    let mut data = vec![0.0f32; 480 * 2];
    let mut block = 0i64;
    let mut render = |blocks: i64| {
        for _ in 0..blocks {
            mixer.render(&mut data, 5_000_000 + block * 10_000_000, 5_000_000);
            block += 1;
        }
    };
    // Past the card's learning.
    render(40);
    let (_, raises) = stats.offset().expect("playing");
    let made = counted(|| {
        clock.stream_timed.store(true, Ordering::Relaxed);
        render(20);
        clock.stream_timed.store(false, Ordering::Relaxed);
        render(20);
    });
    assert_eq!(made, (0, 0), "following a retime allocated or freed memory");
    assert_eq!(
        stats.offset().expect("playing").1,
        raises + 1,
        "not followed"
    );
    // Told to come down again, it does so without memory either.
    let (raised, _) = stats.offset().unwrap();
    let set = FeedSet::new(&[FeedId(0)]).unwrap();
    let made = counted(|| {
        let lower = MixerCommand::LowerNetwork(set, 10_000);
        commands.try_send(lower).unwrap();
        render(200);
    });
    assert_eq!(made, (0, 0), "coming down allocated or freed memory");
    let (now, _) = stats.offset().unwrap();
    assert!((raised - now - 1.0).abs() < 0.1, "{raised} ms, then {now}");
}

/// Feeds that begin at once on a card the mixer knows, of a stream received
/// already, one that is taken back, and a card that changes and is learned
/// again: none of it asks for memory.
#[test]
fn a_feed_that_begins_at_once_allocates_nothing() {
    const PTP: i64 = 1_797_000_000_000_000_000;
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, PTP)));
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    let (mut writer, reader) = ring(1, 480_000);
    writer.put(media.timestamp(media.frame(PTP)), &[0.5; 480_000]);
    let (commands, command_rx) = sync_channel(64);
    let (retired_tx, _retired) = sync_channel(64);
    let mut mixer = Mixer::new(1, 48_000, command_rx, retired_tx);
    let mut stats = Vec::new();
    for id in 0..20 {
        let offset = LinkOffset::automatic(48_000, 480);
        let config = FeedConfig::new(
            reader.clone(),
            clock.clone(),
            media,
            offset,
            1,
            vec![Some(0)],
        );
        let state = feed_state(config, 48_000, 1).unwrap();
        stats.push(state.stats());
        commands
            .try_send(MixerCommand::Add(FeedId(id), state))
            .unwrap();
    }
    // Taken in first by a card nobody has heard yet, and then once it is known.
    let mut data = vec![0.0f32; 480];
    let made = counted(|| {
        for block in 0..100i64 {
            let ahead = if block < 60 { 5_000_000 } else { 30_000_000 };
            mixer.render(&mut data, 5_000_000 + block * 10_000_000, ahead);
        }
    });
    assert_eq!(made, (0, 0), "learning the card allocated or freed memory");
    assert!(stats.iter().all(|s| s.start() == FeedStart::Began));
    for id in 0..20 {
        commands.try_send(MixerCommand::Remove(FeedId(id))).unwrap();
    }
    let offset = LinkOffset::automatic(48_000, 480);
    let config = FeedConfig::new(reader, clock, media, offset, 1, vec![Some(0)]);
    let state = feed_state(config, 48_000, 1).unwrap();
    let late = state.stats();
    commands
        .try_send(MixerCommand::Add(FeedId(20), state))
        .unwrap();
    commands
        .try_send(MixerCommand::RemoveUnheard(FeedId(99)))
        .unwrap();
    let made = counted(|| mixer.render(&mut data, 1_005_000_000, 30_000_000));
    assert_eq!(made, (0, 0), "a feed that began at once allocated or freed");
    assert_eq!(late.start(), FeedStart::Began, "in its first block");
}

/// A stream at 48 kHz played on a card at 44.1 kHz (the resampler's path)
/// with a gap every 100 ms: the accounting counts every frame, logs more
/// runs than the log holds, and ends the last as the feed is removed,
/// all without asking for memory.
#[test]
fn counting_what_was_played_allocates_nothing() {
    const DEVICE: u32 = 44_100;
    const BLOCK: usize = 441;
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    let (mut writer, reader) = ring(1, 48_000);
    let config = FeedConfig::new(
        reader,
        clock,
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        LinkOffset::fixed(48_000, 2400),
        1,
        vec![Some(0), Some(0)],
    );
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, DEVICE, command_rx, retired_tx);
    let state = feed_state(config, DEVICE, 2).unwrap();
    let stats = state.stats();
    let log = stats.delivery_log();
    commands
        .try_send(MixerCommand::Add(FeedId(0), state))
        .unwrap();

    let mut data = vec![0.0f32; BLOCK * 2];
    let tone = vec![0.25f32; 480];
    let mut made = (0, 0);
    // 10 ms blocks; the stream is written up to "now" before each, with
    // its first 5 ms of every 100 never sent.
    for block in 0..1_000i64 {
        let now = block as u32 * 480;
        if block % 10 != 0 {
            writer.put(now, &tone);
        }
        if block == 990 {
            commands.try_send(MixerCommand::Remove(FeedId(0))).unwrap();
        }
        let local = block * 10_000_000;
        let more = counted(|| mixer.render(&mut data, local + 5_000_000, 5_000_000));
        made = (made.0 + more.0, made.1 + more.1);
    }
    assert_eq!(made, (0, 0), "render allocated or freed memory");

    assert!(retired.try_recv().is_ok(), "the feed was not retired");
    let counts = log.counts();
    assert_eq!(
        counts.audio_frames + counts.silent_frames,
        counts.delivered_frames
    );
    assert!(
        counts.runs > 64,
        "{} runs, fewer than the log holds",
        counts.runs
    );
    assert_eq!(counts.open, None, "removal ended the run under way");
    let mut runs = stats.silence_runs();
    let first = runs.next_run().expect("a run");
    assert_eq!(first.index, counts.runs - 64, "the oldest still held");
    assert_eq!(runs.missed(), counts.runs - 64);
    let lost = std::iter::once(first)
        .chain(std::iter::from_fn(|| runs.next_run()))
        .filter(|r| r.cause == SilenceCause::Missing)
        .count();
    assert!(lost > 50, "{lost} lost runs");
}

/// A feed played by a media anchor (see `anyway_stream::anchor`): held,
/// re-anchored and held again, inside the counted blocks, while its stream
/// carries on, without asking for memory.
#[test]
fn an_anchored_feed_held_and_reanchored_allocates_nothing() {
    use anyway_stream::anchor::AnchorWriter;
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    let (mut writer, reader) = ring(1, 48_000);
    let config = FeedConfig::new(
        reader,
        clock,
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        LinkOffset::fixed(48_000, 2400),
        1,
        vec![Some(0), Some(0)],
    );
    let mut anchor = AnchorWriter::new(0);
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, _retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let mut state = feed_state(config, 48_000, 2).unwrap();
    state.anchor_to(anchor.reader());
    let stats = state.stats();
    commands
        .try_send(MixerCommand::Add(FeedId(0), state))
        .unwrap();
    let mut data = vec![0.0f32; 480 * 2];
    let tone = vec![0.25f32; 480];
    let mut made = (0, 0);
    for block in 0..600i64 {
        let now = block as u32 * 480;
        writer.put(
            now.wrapping_add(if block >= 200 { 1_000_000 } else { 0 }),
            &tone,
        );
        match block {
            200 => anchor.hold(0),
            300 => anchor.reanchor(1_000_000),
            450 => anchor.hold(1_000_000),
            500 => anchor.reanchor(1_000_000),
            _ => {}
        }
        let local = block * 10_000_000;
        let more = counted(|| mixer.render(&mut data, local + 5_000_000, 5_000_000));
        made = (made.0 + more.0, made.1 + more.1);
    }
    assert_eq!(made, (0, 0), "render allocated or freed memory");
    let counts = stats.delivery();
    assert_eq!(
        counts.silent_frames_for(SilenceCause::AwaitingDescription),
        150 * 480
    );
    assert_eq!(stats.read().2, 2, "one resync for each re-anchor");
}

/// Resyncs made by the card's callback time jumping and by the clock model
/// being republished, each said with what moved, without asking for memory.
#[test]
fn a_resync_and_what_moved_with_it_allocate_nothing() {
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    let (mut writer, reader) = ring(1, 48_000);
    let config = FeedConfig::new(
        reader,
        clock.clone(),
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        LinkOffset::fixed(48_000, 2400),
        1,
        vec![Some(0), Some(0)],
    );
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, _retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let state = feed_state(config, 48_000, 2).unwrap();
    let stats = state.stats();
    commands
        .try_send(MixerCommand::Add(FeedId(0), state))
        .unwrap();
    let mut data = vec![0.0f32; 480 * 2];
    let tone = vec![0.25f32; 480];
    let mut made = (0, 0);
    // The callback's time jumps 100 ms at block 200; at block 400 the clock
    // model moves PTP time 80 ms on (published between blocks, as the PTP
    // thread does, outside the count).
    let mut skip = 0;
    for block in 0..600i64 {
        if block == 200 {
            skip = 10;
        }
        if block == 400 {
            clock.publish(Some(ClockModel::fixed(0, 80_000_000)));
        }
        let at = block + skip;
        writer.put(at as u32 * 480, &tone);
        let local = at * 10_000_000;
        let more = counted(|| mixer.render(&mut data, local + 5_000_000, 5_000_000));
        made = (made.0 + more.0, made.1 + more.1);
        if block == 200 {
            let detail = stats.last_resync_detail().expect("a resync");
            assert_eq!(detail.callback_moved_ms, Some(100.0));
            assert_eq!(detail.model_moved_ms, None);
        }
    }
    assert_eq!(made, (0, 0), "render allocated or freed memory");
    let detail = stats.last_resync_detail().expect("a resync");
    assert_eq!(detail.model_moved_ms, Some(80.0));
    assert_eq!(detail.ahead_ms, 5.0);
    assert_eq!(stats.read().2, 2, "one resync for each move");
}

/// A feed played by an anchor that watches a record of sleeps: the
/// machine "sleeps" inside the counted blocks, the feed holds as the
/// sleep's silence, and plays again once checked, without asking for
/// memory (the record is polled on the audio thread).
#[cfg(feature = "test-hooks")]
#[test]
fn a_feed_held_after_a_sleep_and_checked_again_allocates_nothing() {
    use anyway_stream::anchor::AnchorWriter;
    use anyway_stream::sleep::SleepMonitor;
    static RECORD: SleepMonitor = SleepMonitor::new();
    RECORD.poll();
    let sleeps = RECORD.cursor();
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    let (mut writer, reader) = ring(1, 48_000);
    let config = FeedConfig::new(
        reader,
        clock,
        MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        LinkOffset::fixed(48_000, 2400),
        1,
        vec![Some(0), Some(0)],
    );
    let mut anchor = AnchorWriter::watching(0, &sleeps);
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, _retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let mut state = feed_state(config, 48_000, 2).unwrap();
    state.anchor_to(anchor.reader());
    let stats = state.stats();
    commands
        .try_send(MixerCommand::Add(FeedId(0), state))
        .unwrap();
    let mut data = vec![0.0f32; 480 * 2];
    let tone = vec![0.25f32; 480];
    let mut made = (0, 0);
    for block in 0..500i64 {
        writer.put(block as u32 * 480, &tone);
        match block {
            200 => RECORD.fake_sleep_for_test(2_000_000_000),
            300 => {
                anchor.checked(RECORD.sleeps());
                anchor.reanchor(0);
            }
            _ => {}
        }
        let local = block * 10_000_000;
        let more = counted(|| mixer.render(&mut data, local + 5_000_000, 5_000_000));
        made = (made.0 + more.0, made.1 + more.1);
    }
    assert_eq!(made, (0, 0), "render allocated or freed memory");
    let counts = stats.delivery();
    let asleep = counts.silent_frames_for(SilenceCause::Sleep);
    // From the sleep to the check, and the link offset and card after it.
    assert!(
        (100 * 480..=110 * 480).contains(&asleep),
        "{asleep} frames asleep"
    );
    assert_eq!(stats.read().2, 1, "one resync, at the check");
    assert_eq!(counts.silent_frames_for(SilenceCause::Missing), 0);
}

/// The guard at the card's output, on blocks the mixer rendered and on
/// blocks of every edge it has to hold (full scale, beyond it, NaN, the
/// infinities, subnormals), for each kind of card, counted as it goes:
/// no memory asked for or given back.
#[test]
fn the_guard_at_the_card_allocates_nothing() {
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, _retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let state = feed_state(feed(), 48_000, 2).unwrap();
    commands
        .try_send(MixerCommand::Add(FeedId(0), state))
        .unwrap();
    let mut data = vec![0.0f32; 480 * 2];
    mixer.render(&mut data, 5_000_000, 5_000_000);
    let edges = [
        1.0,
        -1.0,
        1.5,
        f32::MAX,
        f32::MIN,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MIN_POSITIVE / 4.0,
    ];
    let limits = [
        OutputLimit::FLOAT,
        OutputLimit::FLOAT_HEADROOM,
        OutputLimit::integer(16),
        OutputLimit::integer(24),
        OutputLimit::integer(32),
    ];
    let counters = GuardCounters::new();
    let mut block = edges;

    let made = counted(|| {
        for (n, limit) in (0..200i64).zip(limits.iter().cycle()) {
            mixer.render(&mut data, 15_000_000 + n * 10_000_000, 5_000_000);
            counters.guard(&mut data, *limit);
            block = edges;
            counters.guard(&mut block, *limit);
        }
        std::hint::black_box(counters.read());
    });

    assert_eq!(made, (0, 0), "the guard allocated or freed memory");
    // It did its work inside the counted blocks.
    let counts = counters.read();
    assert!(counts.clamped > 0 && counts.non_finite > 0, "{counts:?}");
}

/// The pacer every device callback passes through, as a card (never paced) and as a device
/// with no clock (found, then paced, then let go when it turns out to have one), for output and
/// input: no memory asked for or given back.
#[test]
fn pacing_a_callback_allocates_nothing() {
    use anyway_stream_audio::pace::{Direction, Pacer};
    for direction in [Direction::Output, Direction::Input] {
        let mut pacer = Pacer::new(48_000, direction);
        let mut now = 1_000_000_000i64;
        let mut paced = 0;
        let made = counted(|| {
            // A card: a block every 10 ms for five seconds.
            for _ in 0..500 {
                now += pacer.wait_ns(now, 480) + 10_000_000;
            }
            // No clock: blocks back to back until found, then a thousand paced ones.
            while !pacer.paced() {
                now += pacer.wait_ns(now, 480) + 10_000;
            }
            for _ in 0..1_000 {
                now += pacer.wait_ns(now, 480) + 10_000;
                paced += usize::from(pacer.block_start_ns().is_some());
            }
            // A clock after all: blocks no sooner than their time, until let go.
            for _ in 0..500 {
                now += pacer.wait_ns(now, 480) + 10_000_000;
            }
        });
        assert_eq!(
            made,
            (0, 0),
            "{direction:?}: the pacer allocated or freed memory"
        );
        assert_eq!(paced, 1_000, "{direction:?}");
        assert!(!pacer.paced(), "{direction:?}: not let go");
    }
}

/// The levels of what a card is given, measured block by block as its
/// callback does, for a card of 64 channels: with nobody watching, from the
/// first block somebody does, for a block longer than any before, and after
/// they have gone.
#[test]
fn measuring_levels_allocates_nothing() {
    let (levels, mut tap) = Levels::new(64);
    let block = vec![0.25f32; 480 * 64];
    let long = vec![0.25f32; 8_192 * 64];
    let unwatched = counted(|| {
        for _ in 0..100 {
            tap.measure(&block);
        }
    });
    assert_eq!(unwatched, (0, 0), "nobody watches");
    let mut watch = levels.watch().unwrap();
    let watched = counted(|| {
        for frames in [1, 48, 480, 0] {
            tap.measure(&block[..frames * 64]);
        }
        tap.measure(&long);
    });
    assert_eq!(watched, (0, 0), "somebody watches");
    let all = watch.read().expect("measured");
    assert!(all.len() == 64 && all.iter().all(|l| l.is_some_and(|l| l.peak == 0.25)));
    drop(watch);
    assert_eq!(counted(|| tap.measure(&block)), (0, 0), "they have gone");
}
