// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The block a sound card is asked for, and a larger one when it runs over at it.
//!
//! On Linux a raw ALSA device is asked for blocks of about 10 ms (see [`first_block`]), and cpal
//! 0.18 keeps two of them in the card's buffer: a 512-frame block at 48 kHz is a 21 ms buffer.
//! Most cards keep up with that, and a smaller buffer is less delay. Some do not. Measured on
//! a Raspberry Pi 5 (2026-12-28), the kernel's loopback card at 512 frames overran 5 to 31 times
//! in 20 s as an input and underran 1 to 42 times as an output, with no callback held up longer
//! than 12 ms: the card itself, clocked by the system's 4 ms tick, ran over a buffer of two such
//! blocks. At 576, 640, 768, 896 and 1024 frames it never did, in 20 s each. cpal does not let
//! a program ask for more blocks in the buffer, only for larger ones.
//!
//! So a card is opened at the small block, and its overruns and underruns are counted. At
//! [`OVERRUNS`] within [`OVERRUN_WINDOW_NS`] it is opened again with blocks half as large again
//! ([`larger_block`]), as often as that keeps happening, up to [`LONGEST_BLOCK_NS`]; an input
//! only as far as its capture delay covers ([`largest_within`]: 768 frames at 48 kHz under the
//! default 25 ms). One that keeps running over at the largest it may have stays there, and its
//! owner is told to raise the capture delay; that is never changed for it. An input read in short
//! blocks because its owner asked ([`crate::Input::open_short`]) goes by the same rule under its
//! shorter delay, which covers hardly any growth: it has failed then, and opened again it starts
//! at the 10 ms block and the default delay. The audio
//! stops for the time the system takes to open it, about what the overruns already cost. The
//! callback is the same one: what it holds (a mixer, a capture buffer) carries on.
//!
//! The delay stays true. An output's block is measured on every callback from the time the
//! card says it will play it, and a link offset is raised when it is short. An input's blocks
//! are stamped with when they were captured; a capture delay has to cover the larger block,
//! which [`crate::Input::block_frames`] tells and the input's report says when it changes.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use cpal::traits::StreamTrait;

use crate::Result;

/// So many overruns or underruns within [`OVERRUN_WINDOW_NS`], and the card is opened with
/// larger blocks.
pub(crate) const OVERRUNS: usize = 3;

/// See [`OVERRUNS`].
pub(crate) const OVERRUN_WINDOW_NS: i64 = 10_000_000_000;

/// No block is made longer than this: two of them in the card's buffer are a tenth of a second.
pub(crate) const LONGEST_BLOCK_NS: i64 = 50_000_000;

/// The most frames a block may have: the callbacks set aside room for so many, and ask for no
/// memory up to it.
pub(crate) const MOST_FRAMES: u32 = crate::RESERVED_FRAMES as u32;

/// The block size to ask a card for first: the power of two nearest above 10 ms, within what
/// the card allows. `None` when the card does not say what it allows, and the choice is left to
/// it.
pub(crate) fn first_block(sample_rate: u32, allowed: &cpal::SupportedBufferSize) -> Option<u32> {
    match allowed {
        cpal::SupportedBufferSize::Range { min, max } => {
            Some((sample_rate / 100).next_power_of_two().clamp(*min, *max))
        }
        cpal::SupportedBufferSize::Unknown => None,
    }
}

/// The block to open a card at after it ran over at `frames`: half as large again, rounded up
/// to 64 frames, within what the card allows, [`LONGEST_BLOCK_NS`] and [`MOST_FRAMES`]. `None`
/// when there is no larger one.
pub(crate) fn larger_block(
    frames: u32,
    sample_rate: u32,
    allowed: &cpal::SupportedBufferSize,
) -> Option<u32> {
    let cpal::SupportedBufferSize::Range { min, max } = *allowed else {
        return None;
    };
    let longest = (i64::from(sample_rate) * LONGEST_BLOCK_NS / 1_000_000_000) as u32;
    let most = max.min(longest).min(MOST_FRAMES);
    let next = (frames.saturating_add(frames.div_ceil(2))).next_multiple_of(64);
    let next = next.max(min).min(most);
    (next > frames).then_some(next)
}

/// The time a capture delay keeps beyond a block's age for the packet's resampling reach
/// (under 1 ms).
pub(crate) const REACH_MS: f64 = 1.0;

/// How old a block's first frame can be when the program is given it, in blocks: measured on
/// a Raspberry Pi 5's loopback card (2026-12-28) at 1.62 blocks at 512 frames (17.3 ms), 1.50
/// at 768 (24.0 ms) and 1.56 at 1024 (33.3 ms), the system's 4 ms tick on top of the block.
pub(crate) const AGE_IN_BLOCKS: f64 = 1.5;

/// The largest block an input may grow to under a capture delay of `delay_ms`: one whose
/// oldest frame, [`AGE_IN_BLOCKS`] blocks old, and the reach still fit in it. 768 frames at
/// 48 kHz under the default 25 ms. An input is never opened again at more, and the delay is
/// never changed for it: its owner is told to raise it instead.
pub(crate) fn largest_within(delay_ms: f64, sample_rate: u32) -> u32 {
    let ms = ((delay_ms - REACH_MS) / AGE_IN_BLOCKS).max(0.0);
    (ms * f64::from(sample_rate) / 1000.0).round() as u32
}

/// What keeps a card's block from growing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    /// The most it may have: for an input, what its capture delay covers.
    Most,
    /// The card takes none larger, or it would be over [`LONGEST_BLOCK_NS`].
    Card,
}

/// The block to open a card at after it ran over at `frames`: [`larger_block`], if it is no
/// more than `most` frames.
pub(crate) fn next_block(
    frames: u32,
    sample_rate: u32,
    allowed: &cpal::SupportedBufferSize,
    most: u32,
) -> std::result::Result<u32, Limit> {
    match larger_block(frames, sample_rate, allowed) {
        Some(next) if next <= most => Ok(next),
        Some(_) => Err(Limit::Most),
        None => Err(Limit::Card),
    }
}

/// A block's length in ms, for a line to show.
pub(crate) fn block_ms(frames: u32, sample_rate: u32) -> f64 {
    f64::from(frames) * 1000.0 / f64::from(sample_rate.max(1))
}

/// The times of the latest overruns, to tell when there were [`OVERRUNS`] within
/// [`OVERRUN_WINDOW_NS`].
#[derive(Default)]
pub(crate) struct Overruns {
    times: [i64; OVERRUNS],
    seen: usize,
}

impl Overruns {
    /// Notes one at local time `now_ns`: whether it makes [`OVERRUNS`] within the window.
    pub(crate) fn note(&mut self, now_ns: i64) -> bool {
        self.times[self.seen % OVERRUNS] = now_ns;
        self.seen += 1;
        // The oldest of the latest OVERRUNS is the one written next.
        self.seen >= OVERRUNS && now_ns - self.times[self.seen % OVERRUNS] <= OVERRUN_WINDOW_NS
    }

    /// Forgets them: a card opened again starts counting afresh.
    pub(crate) fn clear(&mut self) {
        self.seen = 0;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Something a stream's callback holds, lent to it from `home`, where it goes back when the
/// callback is let go: when the stream is dropped (cpal's ALSA host drops its callbacks on the
/// stream's own thread, which the drop waits for). A stream built again takes it from there.
pub(crate) struct Lent<T> {
    item: Option<T>,
    home: Arc<Mutex<Option<T>>>,
}

impl<T> Lent<T> {
    /// A home for `item`, to lend it from.
    pub(crate) fn home(item: T) -> Arc<Mutex<Option<T>>> {
        Arc::new(Mutex::new(Some(item)))
    }

    /// Takes it from `home`: `None` when it is still lent.
    pub(crate) fn take(home: &Arc<Mutex<Option<T>>>) -> Option<Lent<T>> {
        let item = lock(home).take()?;
        Some(Lent {
            item: Some(item),
            home: home.clone(),
        })
    }
}

impl<T> Deref for Lent<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // Only `drop` takes it.
        self.item.as_ref().expect("lent")
    }
}

impl<T> DerefMut for Lent<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.item.as_mut().expect("lent")
    }
}

impl<T> Drop for Lent<T> {
    fn drop(&mut self) {
        *lock(&self.home) = self.item.take();
    }
}

/// Told of each error a card's stream reports, on the thread that reports it, which may lock
/// and allocate (it is not the audio callback): asks for larger blocks at [`OVERRUNS`] within
/// the window.
#[derive(Clone)]
pub(crate) struct Watch(Option<Arc<Watched>>);

struct Watched {
    overruns: Mutex<Overruns>,
    /// Asked for and not yet done: asked once.
    asked: AtomicBool,
    to: Mutex<Sender<Ask>>,
}

impl Watch {
    /// One that never asks: for a card whose block is left to the system.
    pub(crate) fn none() -> Watch {
        Watch(None)
    }

    pub(crate) fn error(&self, kind: cpal::ErrorKind) {
        self.error_at(kind, anyway_stream::net::local_now_ns());
    }

    fn error_at(&self, kind: cpal::ErrorKind, now_ns: i64) {
        let Some(watched) = &self.0 else { return };
        if kind != cpal::ErrorKind::Xrun || !lock(&watched.overruns).note(now_ns) {
            return;
        }
        if !watched.asked.swap(true, Ordering::AcqRel) {
            let _ = lock(&watched.to).send(Ask::Larger);
        }
    }
}

enum Ask {
    Larger,
    Stop,
}

/// What a card's block changed from and to, in frames, as it was opened again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Grown {
    pub from: u32,
    pub to: u32,
}

/// Builds a card's stream at a block (`None`: the system's choice), its errors told to the
/// watch given.
pub(crate) type Build = Box<dyn FnMut(Option<u32>, Watch) -> Result<cpal::Stream> + Send>;

/// A card's stream, opened again with larger blocks when it keeps running over (see the
/// module's words). Dropping it stops the stream.
pub(crate) struct Blocks {
    stream: Arc<Mutex<Option<cpal::Stream>>>,
    frames: Arc<AtomicU32>,
    worker: Option<(Sender<Ask>, JoinHandle<()>)>,
}

impl Blocks {
    /// Builds and starts the stream at `first` frames a block (`None`: the system chooses, and
    /// it is never opened again), and opens it again at larger ones of up to `most` frames.
    /// After each time it is, `grown` is told, on a thread of its own; when that fails at both
    /// the larger and the old block, `failed` is. When it keeps running over at the largest
    /// block it may have, `stuck` is told once, with that block and why it is the largest, and
    /// it runs on at it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        first: Option<u32>,
        sample_rate: u32,
        allowed: cpal::SupportedBufferSize,
        most: u32,
        mut build: Build,
        mut grown: impl FnMut(Grown) + Send + 'static,
        mut failed: impl FnMut(String) + Send + 'static,
        mut stuck: impl FnMut(u32, Limit) + Send + 'static,
    ) -> Result<Blocks> {
        let frames = Arc::new(AtomicU32::new(first.unwrap_or(0)));
        let Some(first) = first else {
            let stream = build(first, Watch::none())?;
            stream.play()?;
            return Ok(Blocks {
                stream: Arc::new(Mutex::new(Some(stream))),
                frames,
                worker: None,
            });
        };
        let (to, asks) = channel();
        let watched = Arc::new(Watched {
            overruns: Mutex::new(Overruns::default()),
            asked: AtomicBool::new(false),
            to: Mutex::new(to.clone()),
        });
        let watch = Watch(Some(watched.clone()));
        let stream = build(Some(first), watch.clone())?;
        stream.play()?;
        let stream = Arc::new(Mutex::new(Some(stream)));
        let (held, told) = (stream.clone(), frames.clone());
        let worker = std::thread::Builder::new()
            .name("card-blocks".into())
            .spawn(move || {
                let mut now = first;
                while let Ok(Ask::Larger) = asks.recv() {
                    let next = match next_block(now, sample_rate, &allowed, most) {
                        Ok(next) => next,
                        Err(limit) => {
                            // Asked is left set: it is as large as it may get, and is told once.
                            stuck(now, limit);
                            continue;
                        }
                    };
                    let mut slot = lock(&held);
                    // Stopped and let go, so that the callback is back for the next one.
                    drop(slot.take());
                    let mut again = |frames| -> Result<cpal::Stream> {
                        let stream = build(Some(frames), watch.clone())?;
                        stream.play()?;
                        Ok(stream)
                    };
                    match again(next) {
                        Ok(stream) => {
                            *slot = Some(stream);
                            drop(slot);
                            told.store(next, Ordering::Relaxed);
                            grown(Grown {
                                from: now,
                                to: next,
                            });
                            now = next;
                            lock(&watched.overruns).clear();
                            watched.asked.store(false, Ordering::Release);
                        }
                        // Asked is left set either way: the card will not take larger blocks,
                        // or nothing runs to watch.
                        Err(larger) => match again(now) {
                            Ok(stream) => {
                                *slot = Some(stream);
                                drop(slot);
                                stuck(now, Limit::Card);
                            }
                            Err(old) => {
                                drop(slot);
                                failed(format!(
                                    "opened again at {next} frames a block it failed \
                                     ({larger}), and at {now} ({old})"
                                ));
                            }
                        },
                    }
                }
            })?;
        Ok(Blocks {
            stream,
            frames,
            worker: Some((to, worker)),
        })
    }

    /// The frames of the card's block: 0 when the system chose it.
    pub(crate) fn frames(&self) -> u32 {
        self.frames.load(Ordering::Relaxed)
    }
}

impl Drop for Blocks {
    fn drop(&mut self) {
        if let Some((to, worker)) = self.worker.take() {
            let _ = to.send(Ask::Stop);
            let _ = worker.join();
        }
        drop(lock(&self.stream).take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY: cpal::SupportedBufferSize = cpal::SupportedBufferSize::Range {
        min: 16,
        max: 262_144,
    };

    #[test]
    fn asks_for_blocks_of_about_ten_milliseconds() {
        assert_eq!(first_block(48_000, &ANY), Some(512));
        assert_eq!(first_block(44_100, &ANY), Some(512));
        assert_eq!(first_block(96_000, &ANY), Some(1024));
    }

    #[test]
    fn keeps_the_block_within_what_the_card_allows() {
        let coarse = cpal::SupportedBufferSize::Range {
            min: 2048,
            max: 8192,
        };
        assert_eq!(first_block(48_000, &coarse), Some(2048));
        let fine = cpal::SupportedBufferSize::Range { min: 16, max: 256 };
        assert_eq!(first_block(48_000, &fine), Some(256));
        assert_eq!(
            first_block(48_000, &cpal::SupportedBufferSize::Unknown),
            None
        );
    }

    /// 512 frames at 48 kHz, the block that overran on the Pi, becomes 768 (16 ms), which did
    /// not; then 1152, 1728 and 2400 (50 ms), and no larger.
    #[test]
    fn a_larger_block_is_half_as_large_again_up_to_fifty_milliseconds() {
        let mut ladder = vec![512];
        while let Some(next) = larger_block(*ladder.last().unwrap(), 48_000, &ANY) {
            ladder.push(next);
        }
        assert_eq!(ladder, [512, 768, 1152, 1728, 2400]);
        // 44.1 kHz: 50 ms is 2205 frames.
        assert_eq!(larger_block(1536, 44_100, &ANY), Some(2205));
        assert_eq!(larger_block(2205, 44_100, &ANY), None);
        // 192 kHz: room is set aside for 8192 frames, which bounds it before 50 ms (9600).
        assert_eq!(larger_block(6912, 192_000, &ANY), Some(MOST_FRAMES));
        assert_eq!(larger_block(MOST_FRAMES, 192_000, &ANY), None);
    }

    /// The default 25 ms capture delay covers 768 frames at 48 kHz (16 ms, a block at most 24 ms
    /// old, and the reach): an input grows from 512 to 768 and no further. A longer delay lets
    /// it grow further; one too short for even the first block lets it grow not at all.
    #[test]
    fn an_input_grows_only_as_far_as_its_capture_delay_covers() {
        let most = largest_within(anyway_stream::capture::DEFAULT_CAPTURE_DELAY_MS, 48_000);
        assert_eq!(most, 768);
        assert_eq!(next_block(512, 48_000, &ANY, most), Ok(768));
        assert_eq!(next_block(768, 48_000, &ANY, most), Err(Limit::Most));
        let most = largest_within(40.0, 48_000);
        assert_eq!(most, 1248);
        assert_eq!(next_block(768, 48_000, &ANY, most), Ok(1152));
        assert_eq!(next_block(1152, 48_000, &ANY, most), Err(Limit::Most));
        // 44.1 kHz: 16 ms is 706 frames, so 512 cannot become 768.
        let most = largest_within(25.0, 44_100);
        assert_eq!(most, 706);
        assert_eq!(next_block(512, 44_100, &ANY, most), Err(Limit::Most));
        assert_eq!(largest_within(10.0, 48_000), 288);
        assert_eq!(
            next_block(512, 48_000, &ANY, largest_within(10.0, 48_000)),
            Err(Limit::Most)
        );
        assert_eq!(largest_within(0.5, 48_000), 0);
        // An output has no capture delay: only the 50 ms bound.
        assert_eq!(next_block(1728, 48_000, &ANY, u32::MAX), Ok(2400));
    }

    #[test]
    fn a_larger_block_stays_within_what_the_card_allows() {
        let capped = cpal::SupportedBufferSize::Range { min: 16, max: 640 };
        assert_eq!(larger_block(512, 48_000, &capped), Some(640));
        assert_eq!(larger_block(640, 48_000, &capped), None);
        let coarse = cpal::SupportedBufferSize::Range {
            min: 1024,
            max: 8192,
        };
        assert_eq!(larger_block(256, 48_000, &coarse), Some(1024));
        assert_eq!(
            larger_block(512, 48_000, &cpal::SupportedBufferSize::Unknown),
            None
        );
    }

    #[test]
    fn three_overruns_within_ten_seconds_ask_for_larger_blocks() {
        let s = 1_000_000_000;
        let mut overruns = Overruns::default();
        assert!(!overruns.note(0));
        assert!(!overruns.note(4 * s));
        assert!(overruns.note(10 * s), "three within 10 s");
        let mut spread = Overruns::default();
        // One every six seconds: never three within ten.
        assert!((0..20).all(|n| !spread.note(n * 6 * s)));
        // Then a burst.
        assert!(!spread.note(120 * s));
        assert!(spread.note(120 * s + 1));
        spread.clear();
        assert!(!spread.note(121 * s));
        assert!(!spread.note(121 * s));
        assert!(spread.note(121 * s));
    }

    /// Only overruns and underruns count, and one ask is sent until it is done.
    #[test]
    fn the_watch_asks_once_for_overruns_only() {
        let (to, asks) = channel();
        let watched = Arc::new(Watched {
            overruns: Mutex::new(Overruns::default()),
            asked: AtomicBool::new(false),
            to: Mutex::new(to),
        });
        let watch = Watch(Some(watched.clone()));
        for _ in 0..10 {
            watch.error_at(cpal::ErrorKind::DeviceChanged, 0);
        }
        assert!(asks.try_recv().is_err());
        for n in 0..10 {
            watch.error_at(cpal::ErrorKind::Xrun, n);
        }
        assert!(matches!(asks.try_recv(), Ok(Ask::Larger)));
        assert!(asks.try_recv().is_err(), "asked once");
        Watch::none().error_at(cpal::ErrorKind::Xrun, 0);
    }

    #[test]
    fn a_lent_thing_goes_home_when_let_go() {
        let home = Lent::home(vec![1, 2]);
        let mut lent = Lent::take(&home).unwrap();
        assert!(Lent::take(&home).is_none(), "it is lent");
        lent.push(3);
        drop(lent);
        assert_eq!(*Lent::take(&home).unwrap(), [1, 2, 3]);
    }
}
