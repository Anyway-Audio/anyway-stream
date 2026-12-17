// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The two audio rings in the shared region.
//!
//! The output ring carries audio from the plug-in to the owning program, the
//! input ring from the program to the plug-in. Each has one writer and one
//! reader. Frame `f` lives in slot `f % RING_FRAMES`, its samples interleaved
//! at the configured channel count.
//!
//! Two contracts the callers keep:
//!
//! - one writer thread per ring: only the plug-in's IO thread writes the
//!   output ring, only the owning program's one thread writes the input ring;
//! - each frame is written at most once per generation. A second write of the
//!   same frame would reuse its tag, so a reader racing it could mix samples
//!   of the two writes.
//!
//! Samples are stored as `AtomicU32` bit patterns (relaxed), so a reader racing
//! a writer is never a data race. Each slot also has a stamp saying which frame
//! of which generation it holds; this is a per-slot seqlock:
//!
//! - writer: stamp = EMPTY, release fence, samples, stamp = tag (release);
//! - reader: stamp == tag (acquire), samples, acquire fence, stamp == tag again.
//!
//! A reader that saw any sample of a newer write sees EMPTY or another tag in
//! its second check and treats the frame as missing. So a frame that was never
//! written, was overwritten by a newer lap, lies in a gap the writer jumped
//! over, or belongs to an earlier generation reads as silence, never as old
//! audio. The heads are bookkeeping for the program; the stamps alone decide
//! what a reader gets.
//!
//! Nothing here locks, allocates or makes a system call.

use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

use crate::region::{Region, HEADER_BYTES, RING_BYTES, RING_SAMPLES};
use crate::RING_FRAMES;

/// The card was reconfigured since the caller attached; attach again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconfigured;

/// The stamp of a slot that holds no frame.
const EMPTY: u64 = u64::MAX;

/// What a slot's stamp holds for `frame` written under `gen`. Only the low
/// 16 bits of the generation reach the tag (the shift drops the rest), so two
/// generations 65,536 apart share tags. That is harmless: reconfigure empties
/// every stamp, so no slot holds a frame of an earlier generation. Frames
/// below 2^48 (about 186 years at 48 kHz) keep the generation bits clear.
fn tag(gen: u32, frame: u64) -> u64 {
    frame ^ ((gen as u64) << 48)
}

#[derive(Clone, Copy)]
pub(crate) enum Dir {
    Output,
    Input,
}

pub(crate) struct Ring<'a> {
    samples: &'a [AtomicU32],
    stamps: &'a [AtomicU64],
    channels: usize,
    gen: u32,
}

/// Silence for a sample that is not a finite number: what a reader that
/// does not trust the writer stores in place of NaN and ±Inf.
fn finite_or_zero(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

impl Region {
    pub(crate) fn ring(&self, dir: Dir, gen: u32, channels: u32) -> Ring<'_> {
        let offset = HEADER_BYTES
            + match dir {
                Dir::Output => 0,
                Dir::Input => RING_BYTES,
            };
        // SAFETY: init/open require ptr to be REGION_BYTES long and 64-aligned,
        // so the ring at `offset` (a multiple of 64) holds RING_SAMPLES u32s
        // then RING_FRAMES u64s, all within the region. Atomics may be shared.
        let (samples, stamps) = unsafe {
            let base = self.ptr.add(offset);
            (
                core::slice::from_raw_parts(base as *const AtomicU32, RING_SAMPLES),
                core::slice::from_raw_parts(
                    base.add(RING_SAMPLES * 4) as *const AtomicU64,
                    RING_FRAMES,
                ),
            )
        };
        Ring {
            samples,
            stamps,
            channels: channels as usize,
            gen,
        }
    }

    /// Marks every slot of both rings empty. For init and reconfigure only.
    pub(crate) fn clear_rings(&self) {
        for dir in [Dir::Output, Dir::Input] {
            for s in self.ring(dir, 0, 1).stamps {
                s.store(EMPTY, Ordering::Relaxed);
            }
        }
    }

    /// Moves `head` up to `end` if that is newer (the heads saturate).
    fn raise(head: &AtomicU64, end: u64) {
        if end > head.load(Ordering::Relaxed) {
            head.store(end, Ordering::Release);
        }
    }

    /// Plug-in side: writes interleaved output frames starting at `frame`.
    /// Does nothing if the card is no longer at generation `gen`.
    pub fn put_output(&self, gen: u32, frame: u64, samples: &[f32]) {
        if let Some((_, outputs)) = self.channels_at(gen) {
            let end = self.ring(Dir::Output, gen, outputs).put(frame, samples);
            Region::raise(&self.header().output_head, end);
        }
    }

    /// Plug-in side: fills `out` with input frames starting at `frame`.
    /// Frames the program has not written, or that the ring no longer holds,
    /// are 0.0. Returns how many frames were missing and adds that to
    /// `input_missing`. If the card is no longer at generation `gen`, `out` is
    /// silenced and nothing else happens (returns 0).
    pub fn take_input(&self, gen: u32, frame: u64, out: &mut [f32]) -> usize {
        let Some((inputs, _)) = self.channels_at(gen) else {
            out.fill(0.0);
            return 0;
        };
        let ring = self.ring(Dir::Input, gen, inputs);
        let missing = ring.frames(out.len()) - ring.take(frame, out, false);
        if missing > 0 {
            self.header()
                .input_missing
                .fetch_add(missing as u64, Ordering::Relaxed);
        }
        missing
    }

    /// Program side: writes interleaved input frames starting at `frame`.
    pub fn put_input(&self, gen: u32, frame: u64, samples: &[f32]) -> Result<(), Reconfigured> {
        let (inputs, _) = self.channels_at(gen).ok_or(Reconfigured)?;
        let end = self.ring(Dir::Input, gen, inputs).put(frame, samples);
        Region::raise(&self.header().input_head, end);
        Ok(())
    }

    /// Program side: fills `out` with output frames starting at `frame`.
    /// Returns how many frames the ring held; the rest are 0.0.
    pub fn take_output(
        &self,
        gen: u32,
        frame: u64,
        out: &mut [f32],
    ) -> Result<usize, Reconfigured> {
        let (_, outputs) = self.channels_at(gen).ok_or(Reconfigured)?;
        Ok(self.ring(Dir::Output, gen, outputs).take(frame, out, false))
    }

    /// One past the newest frame the plug-in has written (saturating).
    pub fn output_head(&self) -> u64 {
        self.header().output_head.load(Ordering::Acquire)
    }

    /// One past the newest frame the program has written (saturating).
    pub fn input_head(&self) -> u64 {
        self.header().input_head.load(Ordering::Acquire)
    }

    /// Input frames the plug-in asked for that were missing, since the last
    /// init or reconfigure.
    pub fn input_missing(&self) -> u64 {
        self.header().input_missing.load(Ordering::Relaxed)
    }
}

impl Ring<'_> {
    /// Whole frames in `len` samples; a partial frame at the end is ignored.
    pub(crate) fn frames(&self, len: usize) -> usize {
        len.checked_div(self.channels).unwrap_or(0)
    }

    /// Writes whole frames of `samples`, the newest RING_FRAMES only.
    /// Returns one past the last frame written (saturating). Never panics:
    /// every index is taken with `get`.
    pub(crate) fn put(&self, frame: u64, samples: &[f32]) -> u64 {
        let ch = self.channels;
        debug_assert_eq!(samples.len() % ch.max(1), 0, "partial frame");
        let n = self.frames(samples.len());
        let skip = n.saturating_sub(RING_FRAMES);
        let first = frame.wrapping_add(skip as u64);
        for i in 0..n - skip {
            let f = first.wrapping_add(i as u64);
            let slot = (f % RING_FRAMES as u64) as usize;
            let k = skip + i;
            let (Some(stamp), Some(src), Some(dst)) = (
                self.stamps.get(slot),
                samples.get(k * ch..(k + 1) * ch),
                self.samples.get(slot * ch..(slot + 1) * ch),
            ) else {
                continue;
            };
            stamp.store(EMPTY, Ordering::Relaxed);
            fence(Ordering::Release);
            for (d, &x) in dst.iter().zip(src) {
                d.store(x.to_bits(), Ordering::Relaxed);
            }
            // A frame whose tag equals EMPTY cannot be stored; it reads as missing.
            stamp.store(tag(self.gen, f), Ordering::Release);
        }
        frame.saturating_add(n as u64)
    }

    /// Fills `out`; returns how many whole frames the ring held. Samples of
    /// missing frames, frames older than the newest RING_FRAMES of the call,
    /// and any partial frame at the end are 0.0. With `sanitize`, a sample
    /// that is NaN or ±Inf reads as 0.0 (each is loaded once). Never panics.
    pub(crate) fn take(&self, frame: u64, out: &mut [f32], sanitize: bool) -> usize {
        let ch = self.channels;
        debug_assert_eq!(out.len() % ch.max(1), 0, "partial frame");
        let n = self.frames(out.len());
        if let Some(tail) = out.get_mut(n * ch..) {
            tail.fill(0.0);
        }
        let skip = n.saturating_sub(RING_FRAMES);
        if let Some(old) = out.get_mut(..skip * ch) {
            old.fill(0.0);
        }
        let first = frame.wrapping_add(skip as u64);
        let mut held = 0;
        for i in 0..n - skip {
            let f = first.wrapping_add(i as u64);
            let t = tag(self.gen, f);
            let slot = (f % RING_FRAMES as u64) as usize;
            let k = skip + i;
            let Some(dst) = out.get_mut(k * ch..(k + 1) * ch) else {
                continue;
            };
            if let (Some(stamp), Some(src)) = (
                self.stamps.get(slot),
                self.samples.get(slot * ch..(slot + 1) * ch),
            ) {
                if t != EMPTY && stamp.load(Ordering::Acquire) == t {
                    for (d, s) in dst.iter_mut().zip(src) {
                        let x = f32::from_bits(s.load(Ordering::Relaxed));
                        *d = if sanitize { finite_or_zero(x) } else { x };
                    }
                    fence(Ordering::Acquire);
                    if stamp.load(Ordering::Relaxed) == t {
                        held += 1;
                        continue;
                    }
                }
            }
            dst.fill(0.0);
        }
        held
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::test_support::Buf;
    use crate::{Region, RING_FRAMES};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    fn card(inputs: u32, outputs: u32) -> (Buf, Region, u32) {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, inputs, outputs, 1) };
        let g = r.generation();
        (b, r, g)
    }

    fn ramp(samples: usize, start: f32) -> Vec<f32> {
        (0..samples).map(|i| start + i as f32).collect()
    }

    #[test]
    fn output_round_trip() {
        let (_b, r, g) = card(2, 2);
        let s = ramp(960, 1.0);
        r.put_output(g, 1_000, &s);
        assert_eq!(r.output_head(), 1_480);
        let mut out = vec![-1.0; 960];
        assert_eq!(r.take_output(g, 1_000, &mut out), Ok(480));
        assert_eq!(out, s);
    }

    #[test]
    fn wraps() {
        let (_b, r, g) = card(2, 2);
        let at = RING_FRAMES as u64 * 3 - 100;
        let s = ramp(960, 1.0);
        r.put_output(g, at, &s);
        let mut out = vec![-1.0; 960];
        assert_eq!(r.take_output(g, at, &mut out), Ok(480));
        assert_eq!(out, s);
        r.put_input(g, at, &s).unwrap();
        assert_eq!(r.take_input(g, at, &mut out), 0);
        assert_eq!(out, s);
    }

    #[test]
    fn input_not_yet_written_is_silence() {
        let (_b, r, g) = card(2, 2);
        let s = ramp(192, 1.0);
        r.put_input(g, 0, &s).unwrap();
        assert_eq!(r.input_head(), 96);
        let mut out = vec![-1.0; 384];
        assert_eq!(r.take_input(g, 0, &mut out), 96);
        assert_eq!(&out[..192], &s[..]);
        assert!(out[192..].iter().all(|&x| x == 0.0));
        assert_eq!(r.input_missing(), 96);
    }

    #[test]
    fn input_too_old_is_silence() {
        let (_b, r, g) = card(2, 2);
        for block in 0..40u64 {
            r.put_input(g, block * 500, &ramp(1_000, 1.0)).unwrap();
        }
        assert_eq!(r.input_head(), 20_000);
        let mut out = vec![-1.0; 192];
        assert_eq!(r.take_input(g, 100, &mut out), 96);
        assert!(out.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn stopped_owner_does_not_repeat() {
        let (_b, r, g) = card(2, 2);
        r.put_input(g, 0, &ramp(8_192 * 2, 1.0)).unwrap();
        for at in [8_192, 16_384] {
            let mut out = vec![-1.0; 1_024];
            assert_eq!(r.take_input(g, at, &mut out), 512);
            assert!(out.iter().all(|&x| x == 0.0), "at {at}");
        }
    }

    #[test]
    fn oversized_call_is_bounded() {
        let (_b, r, g) = card(2, 2);
        let n = RING_FRAMES + 500;
        let s = ramp(n * 2, 1.0);
        r.put_output(g, 0, &s);
        assert_eq!(r.output_head(), n as u64);
        let mut out = vec![-1.0; RING_FRAMES * 2];
        assert_eq!(r.take_output(g, 500, &mut out), Ok(RING_FRAMES));
        assert_eq!(&out[..], &s[1_000..]);
        // An oversized take keeps only its newest RING_FRAMES frames.
        let mut big = vec![-1.0; n * 2];
        assert_eq!(r.take_output(g, 0, &mut big), Ok(RING_FRAMES));
        assert!(big[..1_000].iter().all(|&x| x == 0.0));
        assert_eq!(&big[1_000..], &s[1_000..]);
    }

    #[test]
    fn wild_frame_numbers() {
        let (_b, r, g) = card(2, 2);
        let at = u64::MAX - 10;
        let s = ramp(96, 1.0);
        let mut out = vec![0.0; 96];
        r.put_output(g, at, &s);
        let _ = r.take_output(g, at, &mut out).unwrap();
        r.put_input(g, at, &s).unwrap();
        let _ = r.take_input(g, at, &mut out);
        assert_eq!(r.output_head(), u64::MAX);
        assert_eq!(r.input_head(), u64::MAX);
    }

    #[test]
    fn reconfigure_is_reported() {
        let (_b, r, old) = card(2, 2);
        r.reconfigure(4, 4);
        let s = ramp(192, 1.0);
        let mut out = vec![-1.0; 192];
        assert_eq!(r.put_input(old, 0, &s), Err(Reconfigured));
        assert_eq!(r.take_output(old, 0, &mut out), Err(Reconfigured));
        r.put_output(old, 0, &s);
        r.take_input(old, 0, &mut out);
        assert_eq!(r.output_head(), 0);
        assert_eq!(r.input_head(), 0);
        assert_eq!(r.input_missing(), 0);
        // The new generation works, at the new interleave.
        let g = r.generation();
        r.put_output(g, 0, &s);
        assert_eq!(r.output_head(), 48);
        assert_eq!(r.take_output(g, 0, &mut out), Ok(48));
        assert_eq!(out, s);
    }

    #[test]
    fn old_generation_audio_is_not_heard() {
        let (_b, r, old) = card(2, 2);
        r.put_input(old, 0, &ramp(192, 1.0)).unwrap();
        r.reconfigure(2, 2);
        let g = r.generation();
        let mut out = vec![-1.0; 192];
        assert_eq!(r.take_input(g, 0, &mut out), 96);
        assert!(out.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn gap_after_a_jump_is_silence() {
        let (_b, r, g) = card(2, 2);
        r.put_input(g, 0, &ramp(192, 1.0)).unwrap();
        r.put_input(g, 10_000, &ramp(192, 1.0)).unwrap();
        // Frame 9,000 shares no slot with anything written; frame 8,192 + 10
        // shares slot 10 with frame 10 from the first write.
        let mut out = vec![-1.0; 20];
        assert_eq!(r.take_input(g, 9_000, &mut out), 10);
        assert_eq!(r.take_input(g, RING_FRAMES as u64 + 10, &mut out), 10);
        assert!(out.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn many_channels() {
        let (_b, r, g) = card(256, 256);
        let s = ramp(256 * 48, 1.0);
        let mut out = vec![-1.0; 256 * 48];
        r.put_output(g, 5, &s);
        assert_eq!(r.take_output(g, 5, &mut out), Ok(48));
        assert_eq!(out, s);
        out.fill(-1.0);
        r.put_input(g, 5, &s).unwrap();
        assert_eq!(r.take_input(g, 5, &mut out), 0);
        assert_eq!(out, s);
    }

    #[test]
    fn one_writer_one_reader_threads() {
        const BLOCK: usize = 48;
        const TOTAL: u64 = 200_000;
        let (_b, r, g) = card(2, 2);
        // Frames the reader has finished with, so the writer never laps it.
        let done = Arc::new(AtomicU64::new(0));
        let writer = {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut frame = 0u64;
                let mut s = vec![0.0f32; BLOCK * 2];
                while frame < TOTAL {
                    while frame + BLOCK as u64
                        > done.load(Ordering::Acquire) + RING_FRAMES as u64 / 2
                    {
                        std::hint::spin_loop();
                    }
                    for (i, x) in s.iter_mut().enumerate() {
                        *x = (frame * 2 + i as u64) as f32;
                    }
                    r.put_output(g, frame, &s);
                    frame += BLOCK as u64;
                }
            })
        };
        let mut frame = 0u64;
        let mut out = vec![0.0f32; BLOCK * 2];
        while frame < TOTAL {
            while r.output_head() < frame + BLOCK as u64 {
                std::hint::spin_loop();
            }
            assert_eq!(r.take_output(g, frame, &mut out), Ok(BLOCK));
            for (i, &x) in out.iter().enumerate() {
                assert_eq!(x, (frame * 2 + i as u64) as f32, "frame {frame} sample {i}");
            }
            frame += BLOCK as u64;
            done.store(frame, Ordering::Release);
        }
        writer.join().unwrap();
    }

    #[test]
    fn writer_laps_reader_freely() {
        // Every sample of frame f holds f + 1 (0.0 is reserved for silence);
        // frames stay below 2^24 so f32 holds them exactly.
        const CH: usize = 64;
        const BLOCK: usize = 32;
        const TOTAL: u64 = 2_000_000;
        let (_b, r, g) = card(2, CH as u32);
        let writer = std::thread::spawn(move || {
            let mut s = vec![0.0f32; BLOCK * CH];
            let mut frame = 0u64;
            while frame < TOTAL {
                for (i, x) in s.iter_mut().enumerate() {
                    *x = (frame + (i / CH) as u64 + 1) as f32;
                }
                r.put_output(g, frame, &s);
                frame += BLOCK as u64;
            }
        });
        let mut out = vec![0.0f32; BLOCK * CH];
        let mut checked = 0u64;
        let mut round = 0u64;
        loop {
            let head = r.output_head();
            if head >= TOTAL {
                break;
            }
            // Read near the head and close to one lap behind it, where the
            // writer overwrites the slots being read.
            let back = [0, BLOCK as u64, RING_FRAMES as u64 - BLOCK as u64][(round % 3) as usize];
            round += 1;
            let at = head.saturating_sub(back + BLOCK as u64);
            let held = r.take_output(g, at, &mut out).unwrap();
            let mut seen = 0;
            for (i, frame) in out.chunks(CH).enumerate() {
                if frame[0] == 0.0 {
                    assert!(
                        frame.iter().all(|&x| x == 0.0),
                        "torn silence at {}",
                        at + i as u64
                    );
                    continue;
                }
                let want = (at + i as u64 + 1) as f32;
                assert!(
                    frame.iter().all(|&x| x == want),
                    "frame {} mixed",
                    at + i as u64
                );
                seen += 1;
            }
            assert_eq!(seen, held);
            checked += held as u64;
        }
        writer.join().unwrap();
        assert!(checked > 0);
    }
}
