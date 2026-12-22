// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The level of each channel of the audio a thread handles: the largest
//! sample and the mean square, measured on that thread and read from any
//! other.
//!
//! [`Levels::new`] gives the levels and a [`Tap`], which goes to the audio
//! thread and is given each block. Nothing is measured until somebody asks:
//! while no [`LevelWatch`] is held, [`Tap::measure`] is one relaxed load.
//! While one is, it is one pass over the block and a few atomic operations.
//! It asks for no memory, takes no lock, makes no system call and never
//! waits for the reader; the reader looks again if it met a block being
//! written.
//!
//! A sound card's [`Output`] has one of these for what the card is given;
//! any other thread that has blocks of audio can have its own.
//!
//! [`Output`]: https://docs.rs/anyway-stream-audio/latest/anyway_stream_audio/struct.Output.html

use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// Squares are kept in steps of 2^-36 of full scale squared: a 64-bit count
/// of them wraps after more than an hour at full scale, and only the
/// difference between two reads is used.
const STEP: f64 = (1u64 << 36) as f64;

/// How often a reader looks for whole blocks before it gives up, and after
/// how many looks it lets the writer have the processor.
const LOOKS: u32 = 1_000;
const SPINS: u32 = 100;

/// One channel, written by the audio thread.
#[derive(Debug, Default)]
struct Channel {
    /// The largest sample since last read, as the bits of an `f32` that is
    /// not negative: their order is the numbers' own.
    peak: AtomicU32,
    /// The squares summed since the start, in [`STEP`]s, wrapping.
    squares: AtomicU64,
}

/// The levels of some channels that one thread measures.
#[derive(Debug)]
pub struct Levels {
    watched: AtomicBool,
    channels: Box<[Channel]>,
    /// Frames measured since the start, wrapping.
    frames: AtomicU64,
    /// Odd while a block's sums are being written (a sequence lock, whose
    /// writer never waits), so that one block's squares are never divided
    /// by another's frames.
    writing: AtomicU32,
}

/// One channel's level over the time between two reads, as fractions of
/// full scale: 1.0 is full scale, and audio past it is more.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Level {
    /// The largest sample, its sign left out. Of the samples, not of the
    /// wave between them (not a "true peak").
    pub peak: f32,
    /// The mean of the squared samples, unweighted.
    pub mean_square: f64,
}

impl Level {
    /// The peak in dBFS; minus infinity for digital silence.
    pub fn peak_db(&self) -> f32 {
        20.0 * self.peak.log10()
    }

    /// The root mean square in dBFS: -3.01 for a full-scale sine; minus
    /// infinity for digital silence.
    pub fn rms_db(&self) -> f32 {
        (10.0 * self.mean_square.log10()) as f32
    }
}

impl Levels {
    /// Levels of `channels` channels, and the audio thread's side of them.
    pub fn new(channels: usize) -> (Arc<Levels>, Tap) {
        let levels = Arc::new(Levels {
            watched: AtomicBool::new(false),
            channels: (0..channels).map(|_| Channel::default()).collect(),
            frames: AtomicU64::new(0),
            writing: AtomicU32::new(0),
        });
        let tap = Tap {
            levels: levels.clone(),
            peaks: vec![0.0; channels],
            squares: vec![0.0; channels],
            rest: vec![0.0; channels],
        };
        (levels, tap)
    }

    /// How many channels there are.
    pub fn channels(&self) -> usize {
        self.channels.len()
    }

    /// Measures from now until what this gives is dropped. One at a time,
    /// since a read starts the next peak: `None` while another is held.
    pub fn watch(self: &Arc<Self>) -> Option<LevelWatch> {
        self.watched
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .ok()?;
        let mut watch = LevelWatch {
            levels: self.clone(),
            frames: 0,
            squares: vec![0; self.channels.len()],
        };
        // What was measured for an earlier watch counts for nothing.
        watch.read();
        Some(watch)
    }

    /// The frames and each channel's squares so far, of whole blocks;
    /// `None` if every look met a block being written (its thread was held
    /// up in the middle of one).
    fn totals(&self) -> Option<(u64, Vec<u64>)> {
        for look in 0..LOOKS {
            let before = self.writing.load(Ordering::Acquire);
            let frames = self.frames.load(Ordering::Relaxed);
            let squares = self
                .channels
                .iter()
                .map(|c| c.squares.load(Ordering::Relaxed))
                .collect();
            fence(Ordering::Acquire);
            if before.is_multiple_of(2) && before == self.writing.load(Ordering::Relaxed) {
                return Some((frames, squares));
            }
            if look < SPINS {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
        None
    }
}

/// The audio thread's side of [`Levels`].
#[derive(Debug)]
pub struct Tap {
    levels: Arc<Levels>,
    /// This block's, by channel.
    peaks: Vec<f32>,
    squares: Vec<f32>,
    /// By channel: what the squares so far left over a whole step.
    rest: Vec<f64>,
}

impl Tap {
    /// Measures a block (interleaved, of the tap's channels), if anybody
    /// watches. A sample that is not a number is no peak; a block that has
    /// one, or an infinite one, adds nothing to that channel's mean square.
    #[inline]
    pub fn measure(&mut self, block: &[f32]) {
        if self.levels.watched.load(Ordering::Relaxed) && !self.levels.channels.is_empty() {
            self.measure_block(block);
        }
    }

    fn measure_block(&mut self, block: &[f32]) {
        self.peaks.fill(0.0);
        self.squares.fill(0.0);
        let channels = self.levels.channels.len();
        for frame in block.chunks_exact(channels) {
            let sums = self.peaks.iter_mut().zip(self.squares.iter_mut());
            for (sample, (peak, square)) in frame.iter().zip(sums) {
                let size = sample.abs();
                if size > *peak {
                    *peak = size;
                }
                *square += sample * sample;
            }
        }
        let levels = &*self.levels;
        let writing = levels.writing.load(Ordering::Relaxed);
        levels
            .writing
            .store(writing.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let sums = self.peaks.iter().zip(&self.squares).zip(&mut self.rest);
        for (channel, ((peak, square), rest)) in levels.channels.iter().zip(sums) {
            channel.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
            let steps = f64::from(*square) * STEP + *rest;
            if steps.is_finite() {
                let whole = steps as u64;
                *rest = steps - whole as f64;
                channel.squares.fetch_add(whole, Ordering::Relaxed);
            }
        }
        levels
            .frames
            .fetch_add((block.len() / channels) as u64, Ordering::Relaxed);
        levels
            .writing
            .store(writing.wrapping_add(2), Ordering::Release);
    }
}

/// Somebody watching some [`Levels`]: they are measured until this is
/// dropped. Not for an audio thread: a read asks for memory.
#[derive(Debug)]
pub struct LevelWatch {
    levels: Arc<Levels>,
    /// What had been measured at the last read.
    frames: u64,
    squares: Vec<u64>,
}

impl LevelWatch {
    /// Each channel's level since the last read (at first, since the
    /// watching began). `None` when nothing was measured since: no block
    /// came, so nothing is known, which is not silence.
    pub fn read(&mut self) -> Option<Vec<Level>> {
        let (frames, squares) = self.levels.totals()?;
        let new = frames.wrapping_sub(std::mem::replace(&mut self.frames, frames));
        let last = self.squares.iter_mut().zip(squares);
        let all = self
            .levels
            .channels
            .iter()
            .zip(last)
            .map(|(channel, (last, now))| {
                let steps = now.wrapping_sub(std::mem::replace(last, now));
                let mean_square = steps as f64 / STEP / new.max(1) as f64;
                let peak = f32::from_bits(channel.peak.swap(0, Ordering::Relaxed));
                let rms = mean_square.sqrt() as f32;
                Level {
                    // The peak is taken apart from the squares, so that of a
                    // block which ends between the two may be told a read
                    // early: it is never told as less than the RMS (but for
                    // the sums' rounding, which leaves it as it is).
                    peak: if peak < 0.99 * rms { rms } else { peak },
                    mean_square,
                }
            })
            .collect();
        (new > 0).then_some(all)
    }
}

impl Drop for LevelWatch {
    fn drop(&mut self) {
        self.levels.watched.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 10 ms blocks at 48 kHz of 1 kHz sines, a peak on a sample each
    /// quarter period, by each channel's amplitude.
    fn sines(amplitudes: &[f32]) -> Vec<f32> {
        (0..480)
            .flat_map(|n| {
                let s = (std::f32::consts::TAU * n as f32 / 48.0).sin();
                amplitudes.iter().map(move |a| a * s)
            })
            .collect()
    }

    fn near(level: Level, peak: f32, rms: f32) {
        assert!((level.peak_db() - peak).abs() < 0.05, "{level:?}");
        assert!((level.rms_db() - rms).abs() < 0.05, "{level:?}");
    }

    #[test]
    fn each_channels_peak_and_rms_since_the_last_read() {
        let (levels, mut tap) = Levels::new(3);
        assert_eq!(levels.channels(), 3);
        let mut watch = levels.watch().unwrap();
        assert_eq!(watch.read(), None, "nothing measured is not silence");
        for _ in 0..10 {
            tap.measure(&sines(&[1.0, 0.5, 0.0]));
        }
        let all = watch.read().unwrap();
        near(all[0], 0.0, -3.01);
        near(all[1], -6.02, -9.03);
        assert_eq!(all[2], Level::default());
        assert_eq!(all[2].peak_db(), f32::NEG_INFINITY);
        assert_eq!(all[2].rms_db(), f32::NEG_INFINITY);
        // Each read starts the next.
        tap.measure(&sines(&[0.1, 0.1, 0.1]));
        near(watch.read().unwrap()[0], -20.0, -23.01);
        assert_eq!(watch.read(), None);
    }

    #[test]
    fn nothing_is_measured_while_nobody_watches_and_one_watches_at_a_time() {
        let (levels, mut tap) = Levels::new(1);
        tap.measure(&[1.0; 48]);
        assert_eq!(levels.totals(), Some((0, vec![0])));
        let mut watch = levels.watch().unwrap();
        assert!(levels.watch().is_none(), "one at a time");
        assert_eq!(watch.read(), None);
        tap.measure(&[0.5; 48]);
        near(watch.read().unwrap()[0], -6.02, -6.02);
        tap.measure(&[1.0; 48]);
        drop(watch);
        tap.measure(&[1.0; 48]);
        // The next watch hears nothing of what was before it.
        let mut watch = levels.watch().unwrap();
        assert_eq!(watch.read(), None);
        tap.measure(&[0.25; 48]);
        near(watch.read().unwrap()[0], -12.04, -12.04);
    }

    #[test]
    fn a_very_quiet_channel_keeps_its_level_through_small_blocks() {
        let (levels, mut tap) = Levels::new(1);
        let mut watch = levels.watch().unwrap();
        // One step of 24-bit audio, a 1 ms packet at a time.
        for _ in 0..2_000 {
            tap.measure(&[1.0 / 8_388_608.0; 48]);
        }
        near(watch.read().unwrap()[0], -138.47, -138.47);
    }

    #[test]
    fn samples_that_are_not_numbers_do_not_stop_the_measuring() {
        let (levels, mut tap) = Levels::new(1);
        let mut watch = levels.watch().unwrap();
        tap.measure(&[f32::NAN, 0.5]);
        assert_eq!(watch.read().unwrap()[0].peak, 0.5);
        tap.measure(&[f32::INFINITY, 0.5]);
        assert_eq!(watch.read().unwrap()[0].peak, f32::INFINITY);
        tap.measure(&[0.5; 48]);
        near(watch.read().unwrap()[0], -6.02, -6.02);
    }

    #[test]
    fn odd_blocks_and_no_channels_are_taken() {
        let (levels, mut tap) = Levels::new(2);
        let mut watch = levels.watch().unwrap();
        tap.measure(&[]);
        assert_eq!(watch.read(), None);
        // Half a frame at the end is left out.
        tap.measure(&[0.5, 0.25, 1.0]);
        let all = watch.read().unwrap();
        assert_eq!((all[0].peak, all[1].peak), (0.5, 0.25));
        let (levels, mut tap) = Levels::new(0);
        let mut watch = levels.watch().unwrap();
        tap.measure(&[1.0]);
        assert_eq!(watch.read(), None);
    }

    #[test]
    fn a_read_never_divides_one_blocks_squares_by_anothers_frames() {
        let (levels, mut tap) = Levels::new(2);
        let mut watch = levels.watch().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let writer = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                tap.measure(&[0.5; 960]);
                std::thread::sleep(std::time::Duration::from_micros(20));
            }
        });
        let mut reads = 0;
        let start = std::time::Instant::now();
        while reads < 100 && start.elapsed() < std::time::Duration::from_secs(20) {
            if let Some(all) = watch.read() {
                reads += 1;
                for level in all {
                    near(level, -6.02, -6.02);
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert_eq!(reads, 100);
    }
}
