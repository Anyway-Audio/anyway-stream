// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The region as a writer sees it that shares the memory with a program it
//! does not trust: the Windows driver (design note, "Security boundary").
//!
//! Every field the writer owns (mark, version, counts, generation,
//! instance, owner, output head, missing count, card time and its sequence
//! counter, lead, lag and epoch, late ticks) is only ever stored, never
//! read back: [`KernelView`] keeps its own copies. Fields the program owns
//! (the input ring's samples and stamps, the target and heartbeat) are
//! loaded once each, checked, and then used. Ring slots come only from the
//! frame number modulo the ring length; stamps are only compared; samples
//! read from the input ring are NaN/±Inf-free.
//!
//! Nothing here panics, locks, allocates or makes a system call: the
//! driver calls it at DISPATCH_LEVEL. `KernelView` is `repr(C)` so that the
//! driver's C code holds it (see `windows-driver/src/layout.h`).

use core::sync::atomic::Ordering;

use crate::clock::{CardTime, ClockTarget};
use crate::region::{valid_channels, Init, InitError, Region, MAX_TIMING_FRAMES};
use crate::ring::Dir;

/// The writer's private state for one attached region.
#[repr(C)]
#[derive(Debug)]
pub struct KernelView {
    base: *mut u8,
    gen: u32,
    inputs: u32,
    outputs: u32,
    card_seq: u32,
    output_head: u64,
    input_missing: u64,
    timing_epoch: u32,
    _reserved: u32,
}

/// Size of [`KernelView`] in bytes, for the C header's static assertion.
pub const KERNEL_VIEW_BYTES: usize = core::mem::size_of::<KernelView>();

impl KernelView {
    /// Writes a fresh header into `len` bytes at `ptr` ([`Region::init_with`])
    /// and returns the view that remembers what it wrote.
    ///
    /// # Safety
    /// `ptr` must point to `len` bytes of writable memory that stays mapped
    /// for as long as the returned view is used.
    pub unsafe fn init(ptr: *mut u8, len: usize, init: &Init) -> Result<KernelView, InitError> {
        let v = KernelView::init_unpublished(ptr, len, init)?;
        v.publish();
        Ok(v)
    }

    /// As [`KernelView::init`] but without the mark
    /// ([`Region::init_unpublished`]): an owner's [`Region::open`] refuses
    /// the region until [`KernelView::publish`].
    ///
    /// # Safety
    /// As [`KernelView::init`].
    pub unsafe fn init_unpublished(
        ptr: *mut u8,
        len: usize,
        init: &Init,
    ) -> Result<KernelView, InitError> {
        Region::init_unpublished(ptr, len, init)?;
        Ok(KernelView {
            base: ptr,
            gen: 2,
            inputs: init.inputs,
            outputs: init.outputs,
            card_seq: 0,
            output_head: 0,
            input_missing: 0,
            timing_epoch: 0,
            _reserved: 0,
        })
    }

    /// Stores the region's mark ([`Region::publish`]).
    pub fn publish(&self) {
        self.region().publish();
    }

    fn region(&self) -> Region {
        // `base` passed Region::init_unpublished's null and alignment checks.
        match core::ptr::NonNull::new(self.base) {
            Some(ptr) => Region { ptr },
            None => unreachable!("KernelView base is null"),
        }
    }

    /// The counts this view was made with: `(inputs, outputs)`.
    pub fn channels(&self) -> (u32, u32) {
        (self.inputs, self.outputs)
    }

    /// Input frames asked for that the ring did not hold, since init.
    pub fn input_missing(&self) -> u64 {
        self.input_missing
    }

    /// Writes interleaved output frames (at the view's output count)
    /// starting at `frame`, and the output head.
    pub fn put_output_at(&mut self, frame: u64, samples: &[f32]) {
        if !valid_channels(self.outputs) {
            return;
        }
        let r = self.region();
        let end = r
            .ring(Dir::Output, self.gen, self.outputs)
            .put(frame, samples);
        if end > self.output_head {
            self.output_head = end;
            r.header().output_head.store(end, Ordering::Release);
        }
    }

    /// Fills `out` (interleaved at the view's input count) with input
    /// frames starting at `frame`. Frames the ring does not hold, and any
    /// sample that is NaN or ±Inf, are 0.0. Returns how many frames were
    /// missing, and stores the running total in the header.
    pub fn take_input_at(&mut self, frame: u64, out: &mut [f32]) -> usize {
        if !valid_channels(self.inputs) {
            out.fill(0.0);
            return 0;
        }
        let r = self.region();
        let ring = r.ring(Dir::Input, self.gen, self.inputs);
        let missing = ring.frames(out.len()) - ring.take(frame, out, true);
        if missing > 0 {
            self.input_missing = self.input_missing.wrapping_add(missing as u64);
            r.header()
                .input_missing
                .store(self.input_missing, Ordering::Relaxed);
        }
        missing
    }

    /// The owner's clock target as [`Region::target`] gives it, judged
    /// against this view's generation.
    pub fn target_at(&self, now_ticks: u64, ticks_per_second: f64) -> Option<ClockTarget> {
        self.region()
            .target_for(self.gen, now_ticks, ticks_per_second)
    }

    /// Publishes the card time under the view's own sequence counter.
    pub fn publish_card_time(&mut self, t: CardTime) {
        self.card_seq = self.region().publish_card_time_seq(t, self.card_seq);
    }

    /// Publishes a new input lead and output lag (clamped to
    /// [`MAX_TIMING_FRAMES`]) and bumps the epoch.
    pub fn publish_timing(&mut self, input_lead: u32, output_lag: u32) {
        let lead = input_lead.min(MAX_TIMING_FRAMES);
        let lag = output_lag.min(MAX_TIMING_FRAMES);
        self.region().publish_timing(lead, lag, self.timing_epoch);
        self.timing_epoch = (self.timing_epoch | 1).wrapping_add(1);
    }

    /// Stores the late-tick count.
    pub fn set_late_ticks(&self, late: u64) {
        self.region()
            .header()
            .late_ticks
            .store(late, Ordering::Relaxed);
    }

    /// Stores the owner's process id (for information only).
    pub fn set_owner(&self, pid: u64) {
        self.region().header().owner.store(pid, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::test_support::Buf;
    use crate::{
        CardClock, ClockTarget, FLAG_KERNEL_CLAIM, HOST_CLOCK_QPC, MAX_PPM, REGION_BYTES,
        RING_FRAMES, SAMPLE_RATE,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64};

    const TPS: f64 = 10_000_000.0;

    fn init(inputs: u32, outputs: u32) -> Init {
        Init {
            inputs,
            outputs,
            instance: 5,
            host_clock: HOST_CLOCK_QPC,
            input_lead: 144,
            ticks_per_second: TPS as u64,
            output_lag: 144,
            flags: FLAG_KERNEL_CLAIM,
            owner: 77,
        }
    }

    fn attach(b: &Buf, inputs: u32, outputs: u32) -> (KernelView, Region) {
        let k = unsafe { KernelView::init(b.0, REGION_BYTES, &init(inputs, outputs)) }.unwrap();
        let owner = unsafe { Region::open_with_clock(b.0, HOST_CLOCK_QPC) }.unwrap();
        (k, owner)
    }

    fn word(b: &Buf, offset: usize) -> &AtomicU64 {
        unsafe { &*(b.0.add(offset) as *const AtomicU64) }
    }

    #[test]
    fn an_unpublished_region_is_not_a_card_until_published() {
        let b = Buf::new();
        let k = unsafe { KernelView::init_unpublished(b.0, REGION_BYTES, &init(2, 2)) }.unwrap();
        // A refused ATTACH stops here: the owner must see no card.
        assert_eq!(
            unsafe { Region::open_with_clock(b.0, HOST_CLOCK_QPC) }.err(),
            Some(crate::OpenError::NotACard)
        );
        k.publish();
        let owner = unsafe { Region::open_with_clock(b.0, HOST_CLOCK_QPC) }.unwrap();
        assert_eq!(owner.channels(), Some((2, 2)));
        assert_eq!(owner.instance(), 5);
    }

    #[test]
    fn audio_goes_both_ways() {
        let b = Buf::new();
        let (mut k, owner) = attach(&b, 2, 4);
        let g = owner.generation();
        let out: Vec<f32> = (0..4 * 48).map(|i| i as f32 * 0.001).collect();
        k.put_output_at(1_000, &out);
        let mut got = vec![9.0; 4 * 48];
        assert_eq!(owner.take_output(g, 1_000, &mut got), Ok(48));
        assert_eq!(got, out);
        assert_eq!(owner.output_head(), 1_048);

        let input: Vec<f32> = (0..2 * 48).map(|i| -(i as f32) * 0.001).collect();
        owner.put_input(g, 2_000, &input).unwrap();
        let mut heard = vec![9.0; 2 * 96];
        assert_eq!(k.take_input_at(2_000, &mut heard), 48);
        assert_eq!(&heard[..96], &input[..]);
        assert!(heard[96..].iter().all(|&x| x == 0.0));
        assert_eq!(k.input_missing(), 48);
        assert_eq!(owner.input_missing(), 48);
    }

    #[test]
    fn input_samples_that_are_not_numbers_read_as_silence() {
        let b = Buf::new();
        let (mut k, owner) = attach(&b, 2, 2);
        let g = owner.generation();
        let bad = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.5,
            -f32::NAN,
            1e30,
        ];
        owner.put_input(g, 0, &bad).unwrap();
        let mut got = [7.0f32; 6];
        assert_eq!(k.take_input_at(0, &mut got), 0);
        assert_eq!(got, [0.0, 0.0, 0.0, 0.5, 0.0, 1e30]);
    }

    #[test]
    fn writer_owned_fields_are_never_read_back() {
        let b = Buf::new();
        let (mut k, owner) = attach(&b, 2, 2);
        // A hostile owner scribbles over the generation, counts, output head,
        // missing count and card sequence counter.
        let scribble = |b: &Buf| {
            for off in [
                crate::offsets::GENERATION,
                crate::offsets::INPUTS,
                crate::offsets::OUTPUT_HEAD,
                crate::offsets::INPUT_MISSING,
                crate::offsets::CARD_SEQ,
            ] {
                // Keep 8-byte alignment for the word store.
                word(b, off & !7).store(u64::MAX, Ordering::Relaxed);
            }
        };
        scribble(&b);
        k.put_output_at(10, &[0.25; 2 * 10]);
        assert_eq!(
            owner.output_head(),
            20,
            "head from the view, not the header"
        );
        let mut got = [1.0f32; 2 * 4];
        assert_eq!(k.take_input_at(0, &mut got), 4);
        assert_eq!(owner.input_missing(), 4);
        // The card time is published under the view's own counter: even,
        // so a reader takes it.
        scribble(&b);
        k.publish_card_time(CardTime {
            host_ticks: 5,
            frame: 6,
            ticks_per_frame: 7.0,
        });
        assert_eq!(owner.card_time_rt().map(|t| t.frame), Some(6));
        // The view still writes at its own count and generation.
        assert_eq!(k.channels(), (2, 2));
    }

    #[test]
    fn target_is_judged_against_the_views_generation() {
        let b = Buf::new();
        let (k, owner) = attach(&b, 2, 2);
        let t = ClockTarget {
            host_ticks: 100,
            frame: 0.0,
            ratio: 1.0001,
        };
        owner.publish_target(t, 1_000);
        assert_eq!(k.target_at(1_000, TPS), Some(t));
        // A generation the owner makes up does not change what the view
        // accepts: the owner's next target is published under it and is
        // ignored.
        word(&b, crate::offsets::GENERATION & !7).store(0x0000_0040_0000_0000, Ordering::Relaxed);
        owner.publish_target(t, 1_000);
        assert_eq!(k.target_at(1_000, TPS), None);
    }

    #[test]
    fn timing_publishes_bump_the_epoch() {
        let b = Buf::new();
        let (mut k, owner) = attach(&b, 2, 2);
        assert_eq!(owner.timing().unwrap().epoch, 0);
        k.publish_timing(200, 300);
        let t = owner.timing().unwrap();
        assert_eq!((t.input_lead, t.output_lag, t.epoch), (200, 300, 2));
        k.publish_timing(u32::MAX, 0);
        let t = owner.timing().unwrap();
        assert_eq!(t.input_lead, crate::MAX_TIMING_FRAMES);
        assert_eq!(t.epoch, 4);
    }

    /// xorshift64*: deterministic, no dependency.
    fn rng(mut s: u64) -> impl FnMut() -> u64 {
        move || {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            s.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
    }

    fn ppm(t: &CardTime) -> f64 {
        (TPS / (SAMPLE_RATE as f64 * t.ticks_per_frame) - 1.0) * 1e6
    }

    /// The design note's hostile-writer property: random words written over
    /// the whole region, between and during the writer's calls, never send
    /// a read out of bounds (every slice access is checked, so that would
    /// be a panic here), never give a non-finite sample or card time, and
    /// never move the rate outside ±MAX_PPM.
    #[test]
    fn a_hostile_owner_cannot_break_the_writer() {
        let b = Buf::new();
        let (mut k, _owner) = attach(&b, 8, 8);
        let stop = AtomicBool::new(false);
        let words = REGION_BYTES / 8;
        let base = b.0 as usize;
        std::thread::scope(|s| {
            for seed in 1..=2u64 {
                let stop = &stop;
                s.spawn(move || {
                    let mut next = rng(seed * 0x9E37_79B9);
                    while !stop.load(Ordering::Relaxed) {
                        // Mostly the header and the ring stamps, where it
                        // matters, then anywhere.
                        let r = next();
                        let w = match r % 4 {
                            0 => (r >> 8) as usize % (crate::offsets::LATE_TICKS / 8 + 1),
                            1 => {
                                (crate::offsets::INPUT_RING + crate::offsets::RING_STAMPS) / 8
                                    + (r >> 8) as usize % RING_FRAMES
                            }
                            _ => (r >> 8) as usize % words,
                        };
                        let v = match next() % 8 {
                            0 => f64::INFINITY.to_bits(),
                            1 => f64::NEG_INFINITY.to_bits(),
                            2 => f64::NAN.to_bits(),
                            3 => 0,
                            4 => u64::MAX,
                            5 => (-2.0f64).to_bits(),
                            _ => next(),
                        };
                        let a = unsafe { &*((base + w * 8) as *const AtomicU64) };
                        a.store(v, Ordering::Relaxed);
                    }
                });
            }
            let mut clock = CardClock::new(1_000_000, TPS);
            let mut now = 1_000_000u64;
            let mut frame = 0u64;
            let mut buf = vec![0.0f32; 8 * 64];
            let mut next = rng(42);
            for _ in 0..40_000 {
                now += 10_000 + next() % 20_000; // 1..3 ms
                let target = k.target_at(now, TPS);
                if let Some(t) = target {
                    // Whatever got through is just numbers; the clock copes.
                    let _ = (t.frame, t.ratio);
                }
                let t = clock.advance(now, target);
                assert!(
                    t.ticks_per_frame.is_finite() && t.ticks_per_frame > 0.0,
                    "{t:?}"
                );
                let p = ppm(&t);
                assert!(p.abs() <= MAX_PPM + 1e-6, "rate {p} ppm");
                k.publish_card_time(t);
                let f = t.frame_at(now);
                assert!(f.is_finite());
                let n = (next() % 64) as usize;
                let samples = &mut buf[..8 * n];
                let missing = k.take_input_at(frame, samples);
                assert!(missing <= n);
                assert!(samples.iter().all(|x| x.is_finite()));
                k.put_output_at(frame, samples);
                frame = frame.wrapping_add(n as u64);
                if next().is_multiple_of(1000) {
                    frame = next(); // wild frame numbers
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    /// Single bad targets, each fed straight to the clock for a minute of
    /// card time: the rate stays within ±MAX_PPM and moves at most
    /// SLEW_PPM per period, and nothing becomes non-finite.
    #[test]
    fn wild_targets_keep_the_clock_in_bounds() {
        let cases = [
            (0u64, 0.0f64, 1.0f64),
            (u64::MAX, 0.0, 1.0),
            (0, f64::INFINITY, 1.0),
            (0, f64::NEG_INFINITY, 1.0),
            (0, f64::NAN, 1.0),
            (0, 0.0, 0.0),
            (0, 0.0, -1.0),
            (0, 0.0, -f64::MAX),
            (0, 0.0, f64::INFINITY),
            (0, 0.0, f64::NEG_INFINITY),
            (0, 0.0, f64::NAN),
            (u64::MAX / 2, 1e300, 1e-300),
            (1, -1e300, f64::MIN_POSITIVE),
        ];
        for (host, frame, ratio) in cases {
            let target = ClockTarget {
                host_ticks: host,
                frame,
                ratio,
            };
            let mut clock = CardClock::new(1_000, TPS);
            let mut last = 0.0;
            for i in 1..=600u64 {
                let t = clock.advance(1_000 + i * 1_000_000, Some(target));
                assert!(t.ticks_per_frame.is_finite(), "{target:?}");
                let p = ppm(&t);
                assert!(p.abs() <= MAX_PPM + 1e-6, "{target:?}: {p}");
                assert!(
                    (p - last).abs() <= crate::SLEW_PPM + 1e-6,
                    "{target:?}: {last} -> {p}"
                );
                last = p;
            }
        }
    }
}
