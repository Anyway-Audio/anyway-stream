// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The header of the shared region.
//!
//! Layout: a 16,384-byte header, then the output ring, then the input ring.
//! Each ring is `MAX_CHANNELS * RING_FRAMES` f32 sample slots, interleaved at
//! the configured channel count, followed by `RING_FRAMES` u64 frame stamps
//! (see `ring.rs`).
//!
//! Channel counts are guarded by `generation`: it is odd while a writer is
//! changing them, even when they are stable. Readers take the counts only if
//! the generation was the same even value before and after reading them.
//!
//! Layout version 3 (shared by the Mac card and the Windows card) appends
//! the fields after `card_ticks_per_frame`: which host clock the region's
//! ticks are on and its rate, the geometry (sample rate, ring frames, most
//! channels) that [`Region::open`] checks against this build's constants,
//! the input lead and output lag with their epoch, a late-tick counter and
//! flags. Ring offsets did not move.

use core::ptr::NonNull;
use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// Version 2 came with the rename to Anyway Card (the region is now
/// `/anyway-card`, the header as in version 1); version 3 is that region
/// with the fields described above. A program of the first version meets no
/// region at all, and one that finds a region of another version says to
/// reinstall.
pub const LAYOUT_VERSION: u32 = 3;
pub const SAMPLE_RATE: u32 = 48_000;
pub const RING_FRAMES: usize = 8_192;
pub const MAX_CHANNELS: u32 = 256;
pub const MIN_CHANNELS: u32 = 2;
pub const SHM_NAME: &str = "/anyway-card";

/// `host_clock`: the region's host ticks are Mach absolute time (macOS).
pub const HOST_CLOCK_MACH: u32 = 1;
/// `host_clock`: the region's host ticks are QueryPerformanceCounter values
/// (Windows).
pub const HOST_CLOCK_QPC: u32 = 2;

/// `flags` bit 0: the claim on the card is enforced by the kernel (one
/// pending attach request); the owner must not call `claim`.
pub const FLAG_KERNEL_CLAIM: u32 = 1;

/// The Mac plug-in's input lead and output lag, in frames: what the bridge
/// assumed before layout version 3 carried them.
pub const MAC_INPUT_LEAD: u32 = 144;
pub const MAC_OUTPUT_LAG: u32 = 48;

/// Most frames a published input lead or output lag may be: half a ring.
pub const MAX_TIMING_FRAMES: u32 = (RING_FRAMES / 2) as u32;

pub(crate) const HEADER_BYTES: usize = 16_384;
/// f32 sample slots in one ring.
pub(crate) const RING_SAMPLES: usize = MAX_CHANNELS as usize * RING_FRAMES;
pub(crate) const RING_BYTES: usize =
    RING_SAMPLES * core::mem::size_of::<f32>() + RING_FRAMES * core::mem::size_of::<u64>();

/// Total size of the shared region in bytes.
pub const REGION_BYTES: usize = HEADER_BYTES + 2 * RING_BYTES;

/// "PRDSOCRD" as a little-endian u64; written last by `init`.
pub(crate) const MARK: u64 = u64::from_le_bytes(*b"PRDSOCRD");

#[repr(C, align(64))]
pub(crate) struct Header {
    /// Identifies the region as a card. Written last, with release ordering.
    pub(crate) mark: AtomicU64,
    pub(crate) version: AtomicU32,
    /// Odd while the channel counts are being changed.
    pub(crate) generation: AtomicU32,
    pub(crate) inputs: AtomicU32,
    pub(crate) outputs: AtomicU32,
    /// Chosen by the plug-in at each load, so a program can tell restarts apart.
    pub(crate) instance: AtomicU64,
    /// Process id of the program that owns the card's streams; 0 when none.
    pub(crate) owner: AtomicU64,
    /// One past the newest frame the program has written into the input ring.
    pub(crate) input_head: AtomicU64,
    /// One past the newest frame the plug-in has written into the output ring.
    pub(crate) output_head: AtomicU64,
    /// Frames the plug-in asked for that the input ring did not hold.
    pub(crate) input_missing: AtomicU64,

    // The clock block (see `clock.rs`). Two seqlocks, each with one writer.
    /// Odd while the owner writes the target fields below.
    pub(crate) target_seq: AtomicU32,
    /// Generation the target was published under; any other means unset.
    pub(crate) target_gen: AtomicU32,
    pub(crate) target_host: AtomicU64,
    /// f64 bits.
    pub(crate) target_frame: AtomicU64,
    /// f64 bits.
    pub(crate) target_ratio: AtomicU64,
    /// Host time of the owner's latest publish.
    pub(crate) heartbeat: AtomicU64,
    /// Odd while the plug-in writes the card time fields below.
    pub(crate) card_seq: AtomicU32,
    pub(crate) card_host: AtomicU64,
    pub(crate) card_frame: AtomicU64,
    /// f64 bits.
    pub(crate) card_ticks_per_frame: AtomicU64,

    // Layout version 3. Written by the plug-in or driver at init.
    /// [`HOST_CLOCK_MACH`] or [`HOST_CLOCK_QPC`].
    pub(crate) host_clock: AtomicU32,
    /// [`SAMPLE_RATE`].
    pub(crate) sample_rate: AtomicU32,
    /// Host ticks per second; 0 when the writer does not state it (the
    /// reader then derives it, as before version 3).
    pub(crate) ticks_per_second: AtomicU64,
    /// [`RING_FRAMES`].
    pub(crate) ring_frames: AtomicU32,
    /// [`MAX_CHANNELS`].
    pub(crate) max_channels: AtomicU32,
    /// Frames ahead of the card's time the owner writes input.
    pub(crate) input_lead: AtomicU32,
    /// Frames behind the card's time the owner reads output.
    pub(crate) output_lag: AtomicU32,
    /// Bumped (with release ordering) after each change of lead or lag.
    pub(crate) timing_epoch: AtomicU32,
    /// [`FLAG_KERNEL_CLAIM`].
    pub(crate) flags: AtomicU32,
    /// Ticks that came more than one tick period late.
    pub(crate) late_ticks: AtomicU64,
}

const _: () = assert!(core::mem::size_of::<Header>() <= HEADER_BYTES);
const _: () = assert!(core::mem::align_of::<Header>() <= 64);

/// Byte offsets of every header field, for the C header (`layout.h`) and
/// for anyone porting the layout: a test checks each one.
pub mod offsets {
    use super::Header;
    use core::mem::offset_of;
    pub const MARK: usize = offset_of!(Header, mark);
    pub const VERSION: usize = offset_of!(Header, version);
    pub const GENERATION: usize = offset_of!(Header, generation);
    pub const INPUTS: usize = offset_of!(Header, inputs);
    pub const OUTPUTS: usize = offset_of!(Header, outputs);
    pub const INSTANCE: usize = offset_of!(Header, instance);
    pub const OWNER: usize = offset_of!(Header, owner);
    pub const INPUT_HEAD: usize = offset_of!(Header, input_head);
    pub const OUTPUT_HEAD: usize = offset_of!(Header, output_head);
    pub const INPUT_MISSING: usize = offset_of!(Header, input_missing);
    pub const TARGET_SEQ: usize = offset_of!(Header, target_seq);
    pub const TARGET_GEN: usize = offset_of!(Header, target_gen);
    pub const TARGET_HOST: usize = offset_of!(Header, target_host);
    pub const TARGET_FRAME: usize = offset_of!(Header, target_frame);
    pub const TARGET_RATIO: usize = offset_of!(Header, target_ratio);
    pub const HEARTBEAT: usize = offset_of!(Header, heartbeat);
    pub const CARD_SEQ: usize = offset_of!(Header, card_seq);
    pub const CARD_HOST: usize = offset_of!(Header, card_host);
    pub const CARD_FRAME: usize = offset_of!(Header, card_frame);
    pub const CARD_TICKS_PER_FRAME: usize = offset_of!(Header, card_ticks_per_frame);
    pub const HOST_CLOCK: usize = offset_of!(Header, host_clock);
    pub const SAMPLE_RATE: usize = offset_of!(Header, sample_rate);
    pub const TICKS_PER_SECOND: usize = offset_of!(Header, ticks_per_second);
    pub const RING_FRAMES: usize = offset_of!(Header, ring_frames);
    pub const MAX_CHANNELS: usize = offset_of!(Header, max_channels);
    pub const INPUT_LEAD: usize = offset_of!(Header, input_lead);
    pub const OUTPUT_LAG: usize = offset_of!(Header, output_lag);
    pub const TIMING_EPOCH: usize = offset_of!(Header, timing_epoch);
    pub const FLAGS: usize = offset_of!(Header, flags);
    pub const LATE_TICKS: usize = offset_of!(Header, late_ticks);
    /// Offset of the output ring; the input ring follows it.
    pub const OUTPUT_RING: usize = super::HEADER_BYTES;
    pub const INPUT_RING: usize = super::HEADER_BYTES + super::RING_BYTES;
    /// Offset of the stamps within a ring.
    pub const RING_STAMPS: usize = super::RING_SAMPLES * 4;
    pub const RING_BYTES: usize = super::RING_BYTES;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// The memory is not an initialised card region.
    NotACard,
    /// The region was written with a different layout version.
    Version { found: u32, expected: u32 },
    /// The region's sample rate, ring length or most channels differ from
    /// this build's.
    Geometry,
    /// The region's ticks are on another host clock than the reader's.
    HostClock { found: u32, expected: u32 },
}

/// Why [`Region::init_with`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitError {
    /// The memory is not exactly [`REGION_BYTES`] long.
    Length,
    /// The memory is not aligned to 64 bytes.
    Alignment,
    /// A channel count is outside [`MIN_CHANNELS`]..=[`MAX_CHANNELS`].
    Channels,
    /// The input lead or output lag is above [`MAX_TIMING_FRAMES`].
    Timing,
}

/// What [`Region::init_with`] writes into a fresh header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Init {
    pub inputs: u32,
    pub outputs: u32,
    pub instance: u64,
    /// [`HOST_CLOCK_MACH`] or [`HOST_CLOCK_QPC`].
    pub host_clock: u32,
    pub input_lead: u32,
    /// Host ticks per second, or 0 for "not stated".
    pub ticks_per_second: u64,
    pub output_lag: u32,
    pub flags: u32,
    /// The owner's process id for information, 0 for none.
    pub owner: u64,
}

/// The input lead and output lag the card asks the owner to keep, and the
/// epoch they were published under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub input_lead: u32,
    pub output_lag: u32,
    pub epoch: u32,
}

/// A view of the shared region. It does not own the memory.
#[derive(Clone, Copy)]
pub struct Region {
    /// Non-null and 64-aligned: every constructor checks it.
    pub(crate) ptr: NonNull<u8>,
}

// SAFETY: every shared field is an atomic; the pointer is only a handle.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

/// True for a channel count the card supports.
pub fn valid_channels(n: u32) -> bool {
    (MIN_CHANNELS..=MAX_CHANNELS).contains(&n)
}

/// `ptr` as a `NonNull`, if it is non-null and aligned to 64 bytes.
fn checked(ptr: *mut u8) -> Option<NonNull<u8>> {
    if !(ptr as usize).is_multiple_of(64) {
        return None;
    }
    NonNull::new(ptr)
}

impl Region {
    pub(crate) fn header(&self) -> &Header {
        // SAFETY: every constructor checked that ptr is non-null and
        // 64-aligned, and its caller promised REGION_BYTES that stay mapped.
        unsafe { self.ptr.cast::<Header>().as_ref() }
    }

    /// The Mac plug-in's init: [`Region::init_with`] with the Mach host
    /// clock, ticks per second not stated, the Mac's input lead and output
    /// lag, no flags and no owner.
    ///
    /// # Safety
    /// `ptr` must point to `REGION_BYTES` of writable memory, aligned to at
    /// least 64 bytes, that stays mapped for as long as the returned value or
    /// any copy of it is used.
    pub unsafe fn init(ptr: *mut u8, inputs: u32, outputs: u32, instance: u64) -> Region {
        assert!(valid_channels(inputs) && valid_channels(outputs));
        let init = Init {
            inputs,
            outputs,
            instance,
            host_clock: HOST_CLOCK_MACH,
            input_lead: MAC_INPUT_LEAD,
            ticks_per_second: 0,
            output_lag: MAC_OUTPUT_LAG,
            flags: 0,
            owner: 0,
        };
        match Region::init_with(ptr, REGION_BYTES, &init) {
            Ok(r) => r,
            Err(e) => panic!("Region::init: {e:?}"),
        }
    }

    /// Writes a fresh header: the version and geometry, `init`'s fields,
    /// generation 2, zero heads, no clock target and a zeroed card time,
    /// and marks every ring slot empty. Only stores: nothing in the memory
    /// is read, so a writer that shares it with an untrusted program can
    /// call it. Never panics.
    ///
    /// # Safety
    /// `ptr` must point to `len` bytes of writable memory that stays mapped
    /// for as long as the returned value or any copy of it is used.
    pub unsafe fn init_with(ptr: *mut u8, len: usize, init: &Init) -> Result<Region, InitError> {
        let r = Region::init_unpublished(ptr, len, init)?;
        r.publish();
        Ok(r)
    }

    /// [`Region::init_with`] without its last store: the header is written
    /// but the mark stays 0, so [`Region::open`] still refuses the memory
    /// (`NotACard`) until [`Region::publish`]. A writer that may still
    /// refuse the region after writing it (the Windows driver's ATTACH,
    /// which decides its claim after the header is written) publishes only
    /// once the region is really in use, so a refused owner never sees a
    /// card.
    ///
    /// # Safety
    /// As [`Region::init_with`].
    pub unsafe fn init_unpublished(
        ptr: *mut u8,
        len: usize,
        init: &Init,
    ) -> Result<Region, InitError> {
        if len != REGION_BYTES {
            return Err(InitError::Length);
        }
        let ptr = checked(ptr).ok_or(InitError::Alignment)?;
        if !valid_channels(init.inputs) || !valid_channels(init.outputs) {
            return Err(InitError::Channels);
        }
        if init.input_lead > MAX_TIMING_FRAMES || init.output_lag > MAX_TIMING_FRAMES {
            return Err(InitError::Timing);
        }
        let r = Region { ptr };
        let h = r.header();
        h.mark.store(0, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        h.version.store(LAYOUT_VERSION, Ordering::Relaxed);
        h.generation.store(2, Ordering::Relaxed);
        h.inputs.store(init.inputs, Ordering::Relaxed);
        h.outputs.store(init.outputs, Ordering::Relaxed);
        h.instance.store(init.instance, Ordering::Relaxed);
        h.owner.store(init.owner, Ordering::Relaxed);
        h.input_head.store(0, Ordering::Relaxed);
        h.output_head.store(0, Ordering::Relaxed);
        h.input_missing.store(0, Ordering::Relaxed);
        h.host_clock.store(init.host_clock, Ordering::Relaxed);
        h.sample_rate.store(SAMPLE_RATE, Ordering::Relaxed);
        h.ticks_per_second
            .store(init.ticks_per_second, Ordering::Relaxed);
        h.ring_frames.store(RING_FRAMES as u32, Ordering::Relaxed);
        h.max_channels.store(MAX_CHANNELS, Ordering::Relaxed);
        h.input_lead.store(init.input_lead, Ordering::Relaxed);
        h.output_lag.store(init.output_lag, Ordering::Relaxed);
        h.timing_epoch.store(0, Ordering::Relaxed);
        h.flags.store(init.flags, Ordering::Relaxed);
        h.late_ticks.store(0, Ordering::Relaxed);
        r.clear_clock();
        r.clear_rings();
        Ok(r)
    }

    /// Stores the mark (release): every store [`Region::init_unpublished`]
    /// made is visible to an owner whose [`Region::open`] sees it.
    pub fn publish(&self) {
        self.header().mark.store(MARK, Ordering::Release);
    }

    /// Checks the mark, version and geometry of memory that `init` filled
    /// in. Does not check the host clock: see [`Region::open_with_clock`].
    ///
    /// # Safety
    /// `ptr` must point to `REGION_BYTES` of memory, aligned to at least 64
    /// bytes, that stays mapped for as long as the returned value or any
    /// copy of it is used.
    pub unsafe fn open(ptr: *mut u8) -> Result<Region, OpenError> {
        // Null or misaligned memory is no card; it is never read.
        let ptr = checked(ptr).ok_or(OpenError::NotACard)?;
        let r = Region { ptr };
        let h = r.header();
        if h.mark.load(Ordering::Acquire) != MARK {
            return Err(OpenError::NotACard);
        }
        let found = h.version.load(Ordering::Relaxed);
        if found != LAYOUT_VERSION {
            return Err(OpenError::Version {
                found,
                expected: LAYOUT_VERSION,
            });
        }
        if h.sample_rate.load(Ordering::Relaxed) != SAMPLE_RATE
            || h.ring_frames.load(Ordering::Relaxed) != RING_FRAMES as u32
            || h.max_channels.load(Ordering::Relaxed) != MAX_CHANNELS
        {
            return Err(OpenError::Geometry);
        }
        Ok(r)
    }

    /// [`Region::open`], and also refuses a region whose ticks are not on
    /// `host_clock` ([`HOST_CLOCK_MACH`] or [`HOST_CLOCK_QPC`]).
    ///
    /// # Safety
    /// Same requirements on `ptr` as `open`.
    pub unsafe fn open_with_clock(ptr: *mut u8, host_clock: u32) -> Result<Region, OpenError> {
        let r = Region::open(ptr)?;
        let found = r.host_clock();
        if found != host_clock {
            return Err(OpenError::HostClock {
                found,
                expected: host_clock,
            });
        }
        Ok(r)
    }

    /// A view of memory this process filled in with `init`, without reading
    /// the mark or version again. For the plug-in, which made the region and
    /// keeps it for its whole life: nothing written to the header later can
    /// take the view away. Every ring call still checks the counts.
    ///
    /// # Safety
    /// `ptr` was returned through `init` in this process and stays mapped
    /// for as long as the returned value or any copy of it is used.
    pub unsafe fn from_init(ptr: *mut u8) -> Region {
        match checked(ptr) {
            Some(ptr) => Region { ptr },
            None => panic!("Region::from_init: null or misaligned pointer"),
        }
    }

    pub fn generation(&self) -> u32 {
        self.header().generation.load(Ordering::Acquire)
    }

    /// `(inputs, outputs)`, or None while a reconfigure is in progress.
    pub fn channels(&self) -> Option<(u32, u32)> {
        self.generation_and_channels().map(|(_, counts)| counts)
    }

    /// `(inputs, outputs)` if the stable generation is `gen`, else None.
    /// Also None for counts out of range, so a damaged header cannot send the
    /// rings out of bounds.
    pub(crate) fn channels_at(&self, gen: u32) -> Option<(u32, u32)> {
        match self.generation_and_channels() {
            Some((g, (i, o))) if g == gen && valid_channels(i) && valid_channels(o) => Some((i, o)),
            _ => None,
        }
    }

    fn generation_and_channels(&self) -> Option<(u32, (u32, u32))> {
        let h = self.header();
        let before = h.generation.load(Ordering::Acquire);
        if before % 2 == 1 {
            return None;
        }
        let counts = (
            h.inputs.load(Ordering::Relaxed),
            h.outputs.load(Ordering::Relaxed),
        );
        fence(Ordering::Acquire);
        (h.generation.load(Ordering::Relaxed) == before).then_some((before, counts))
    }

    pub fn instance(&self) -> u64 {
        self.header().instance.load(Ordering::Relaxed)
    }

    /// Which host clock the region's ticks are on: [`HOST_CLOCK_MACH`] or
    /// [`HOST_CLOCK_QPC`].
    pub fn host_clock(&self) -> u32 {
        self.header().host_clock.load(Ordering::Relaxed)
    }

    /// Host ticks per second as the card's writer stated it, or None when
    /// it did not (0).
    pub fn ticks_per_second(&self) -> Option<u64> {
        match self.header().ticks_per_second.load(Ordering::Relaxed) {
            0 => None,
            t => Some(t),
        }
    }

    /// The flags word: see [`FLAG_KERNEL_CLAIM`].
    pub fn flags(&self) -> u32 {
        self.header().flags.load(Ordering::Relaxed)
    }

    /// Ticks the card's writer counted as more than one tick period late.
    pub fn late_ticks(&self) -> u64 {
        self.header().late_ticks.load(Ordering::Relaxed)
    }

    /// The input lead and output lag, read whole: the epoch is the same
    /// before and after (each change of lead or lag bumps it). None if the
    /// writer was changing them on each of many tries.
    pub fn timing(&self) -> Option<Timing> {
        let h = self.header();
        for _ in 0..1024 {
            let epoch = h.timing_epoch.load(Ordering::Acquire);
            if epoch % 2 == 1 {
                core::hint::spin_loop();
                continue;
            }
            let input_lead = h.input_lead.load(Ordering::Relaxed);
            let output_lag = h.output_lag.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if h.timing_epoch.load(Ordering::Relaxed) == epoch {
                return Some(Timing {
                    input_lead,
                    output_lag,
                    epoch,
                });
            }
            core::hint::spin_loop();
        }
        None
    }

    /// Writer side: publishes a new input lead and output lag, then bumps
    /// the epoch with release ordering (the `CardIo::timing_epoch`
    /// contract). `epoch` is the writer's own count of publishes (the
    /// value to store); the header's is never read back. Values above
    /// [`MAX_TIMING_FRAMES`] are clamped.
    pub fn publish_timing(&self, input_lead: u32, output_lag: u32, epoch: u32) {
        let h = self.header();
        // An odd epoch while writing, so a reader racing the two stores
        // never takes a mix with the old epoch.
        h.timing_epoch.store(epoch | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        h.input_lead
            .store(input_lead.min(MAX_TIMING_FRAMES), Ordering::Relaxed);
        h.output_lag
            .store(output_lag.min(MAX_TIMING_FRAMES), Ordering::Relaxed);
        h.timing_epoch
            .store((epoch | 1).wrapping_add(1), Ordering::Release);
    }

    /// Changes the channel counts, zeroes both heads and the missing counter,
    /// and empties both rings. The clock target becomes unset (it was
    /// published under the old generation); the card time is left alone, so
    /// the card's frame count carries on.
    /// Only one writer (the plug-in) may call this at a time.
    pub fn reconfigure(&self, inputs: u32, outputs: u32) {
        assert!(valid_channels(inputs) && valid_channels(outputs));
        let h = self.header();
        let g = h.generation.load(Ordering::Relaxed);
        h.generation.store(g.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        h.input_head.store(0, Ordering::Relaxed);
        h.output_head.store(0, Ordering::Relaxed);
        h.input_missing.store(0, Ordering::Relaxed);
        self.clear_rings();
        h.inputs.store(inputs, Ordering::Relaxed);
        h.outputs.store(outputs, Ordering::Relaxed);
        h.generation
            .store((g | 1).wrapping_add(1), Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn set_version_for_tests(&self, v: u32) {
        self.header().version.store(v, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn set_generation_for_tests(&self, g: u32) {
        self.header().generation.store(g, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::REGION_BYTES;
    use std::alloc::{alloc_zeroed, dealloc, Layout};

    /// Zeroed heap memory of REGION_BYTES, aligned like a mapping.
    pub(crate) struct Buf(pub(crate) *mut u8, Layout);
    impl Buf {
        pub(crate) fn new() -> Buf {
            let layout = Layout::from_size_align(REGION_BYTES, 16_384).unwrap();
            let p = unsafe { alloc_zeroed(layout) };
            assert!(!p.is_null());
            Buf(p, layout)
        }
    }
    impl Drop for Buf {
        fn drop(&mut self) {
            unsafe { dealloc(self.0, self.1) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::Buf;
    use super::*;

    #[test]
    fn init_then_open_agrees() {
        let b = Buf::new();
        unsafe { Region::init(b.0, 2, 2, 7) };
        let r = unsafe { Region::open(b.0) }.unwrap();
        assert_eq!(r.channels(), Some((2, 2)));
        assert_eq!(r.generation(), 2);
        assert_eq!(r.instance(), 7);
    }

    #[test]
    fn open_rejects_null_and_misaligned_pointers() {
        assert_eq!(
            unsafe { Region::open(std::ptr::null_mut()) }.err(),
            Some(OpenError::NotACard)
        );
        let b = Buf::new();
        assert_eq!(
            unsafe { Region::open(b.0.wrapping_add(8)) }.err(),
            Some(OpenError::NotACard)
        );
    }

    #[test]
    fn open_rejects_blank_memory() {
        let b = Buf::new();
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::NotACard)
        );
    }

    #[test]
    fn open_rejects_other_version() {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 7) };
        r.set_version_for_tests(2);
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::Version {
                found: 2,
                expected: 3
            })
        );
    }

    #[test]
    fn reconfigure_bumps_generation() {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 7) };
        r.reconfigure(64, 16);
        assert_eq!(r.generation(), 4);
        assert_eq!(r.channels(), Some((64, 16)));
    }

    #[test]
    fn channels_unknown_while_generation_is_odd() {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 7) };
        r.set_generation_for_tests(3);
        assert_eq!(r.channels(), None);
        r.set_generation_for_tests(4);
        assert_eq!(r.channels(), Some((2, 2)));
    }

    #[test]
    fn valid_channels_range() {
        for n in [0, 1, 257] {
            assert!(!valid_channels(n), "{n}");
        }
        for n in [2, 3, 256] {
            assert!(valid_channels(n), "{n}");
        }
    }
}

#[cfg(test)]
mod v3_tests {
    use super::test_support::Buf;
    use super::*;

    fn header_u32(b: &Buf, offset: usize) -> &AtomicU32 {
        unsafe { &*(b.0.add(offset) as *const AtomicU32) }
    }

    fn qpc_init() -> Init {
        Init {
            inputs: 8,
            outputs: 16,
            instance: 99,
            host_clock: HOST_CLOCK_QPC,
            input_lead: 144,
            ticks_per_second: 10_000_000,
            output_lag: 96,
            flags: FLAG_KERNEL_CLAIM,
            owner: 1234,
        }
    }

    #[test]
    fn init_unpublished_writes_everything_but_the_mark() {
        let b = Buf::new();
        let r = unsafe { Region::init_unpublished(b.0, REGION_BYTES, &qpc_init()) }.unwrap();
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::NotACard)
        );
        r.publish();
        let o = unsafe { Region::open(b.0) }.unwrap();
        assert_eq!(o.channels(), Some((8, 16)));
    }

    #[test]
    fn v3_init_then_open_round_trip() {
        let b = Buf::new();
        unsafe { Region::init_with(b.0, REGION_BYTES, &qpc_init()) }.unwrap();
        let r = unsafe { Region::open_with_clock(b.0, HOST_CLOCK_QPC) }.unwrap();
        assert_eq!(r.channels(), Some((8, 16)));
        assert_eq!(r.instance(), 99);
        assert_eq!(r.host_clock(), HOST_CLOCK_QPC);
        assert_eq!(r.ticks_per_second(), Some(10_000_000));
        assert_eq!(r.flags(), FLAG_KERNEL_CLAIM);
        assert_eq!(r.late_ticks(), 0);
        assert_eq!(
            r.timing(),
            Some(Timing {
                input_lead: 144,
                output_lag: 96,
                epoch: 0
            })
        );
        let h = r.header();
        assert_eq!(h.version.load(Ordering::Relaxed), 3);
        assert_eq!(h.sample_rate.load(Ordering::Relaxed), SAMPLE_RATE);
        assert_eq!(h.ring_frames.load(Ordering::Relaxed), RING_FRAMES as u32);
        assert_eq!(h.max_channels.load(Ordering::Relaxed), MAX_CHANNELS);
        assert_eq!(h.owner.load(Ordering::Relaxed), 1234);
    }

    #[test]
    fn mac_init_writes_mac_values() {
        let b = Buf::new();
        unsafe { Region::init(b.0, 2, 2, 7) };
        let r = unsafe { Region::open_with_clock(b.0, HOST_CLOCK_MACH) }.unwrap();
        assert_eq!(r.ticks_per_second(), None);
        assert_eq!(r.flags(), 0);
        let t = r.timing().unwrap();
        assert_eq!(
            (t.input_lead, t.output_lag),
            (MAC_INPUT_LEAD, MAC_OUTPUT_LAG)
        );
        assert_eq!(r.header().owner.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn open_refuses_another_host_clock() {
        let b = Buf::new();
        unsafe { Region::init_with(b.0, REGION_BYTES, &qpc_init()) }.unwrap();
        assert_eq!(
            unsafe { Region::open_with_clock(b.0, HOST_CLOCK_MACH) }.err(),
            Some(OpenError::HostClock {
                found: HOST_CLOCK_QPC,
                expected: HOST_CLOCK_MACH
            })
        );
        // `open` alone does not look at the clock.
        assert!(unsafe { Region::open(b.0) }.is_ok());
    }

    #[test]
    fn open_refuses_other_geometry() {
        for (offset, wrong) in [
            (offsets::RING_FRAMES, RING_FRAMES as u32 / 2),
            (offsets::MAX_CHANNELS, 64),
            (offsets::SAMPLE_RATE, 96_000),
        ] {
            let b = Buf::new();
            unsafe { Region::init(b.0, 2, 2, 7) };
            header_u32(&b, offset).store(wrong, Ordering::Relaxed);
            assert_eq!(
                unsafe { Region::open(b.0) }.err(),
                Some(OpenError::Geometry),
                "offset {offset}"
            );
        }
    }

    #[test]
    fn open_refuses_version_1() {
        let b = Buf::new();
        unsafe { Region::init(b.0, 2, 2, 7) };
        header_u32(&b, offsets::VERSION).store(1, Ordering::Relaxed);
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::Version {
                found: 1,
                expected: 3
            })
        );
    }

    #[test]
    fn init_with_refuses_bad_arguments() {
        let b = Buf::new();
        let ok = qpc_init();
        let refuse = |ptr: *mut u8, len: usize, init: Init| {
            unsafe { Region::init_with(ptr, len, &init) }.err()
        };
        assert_eq!(refuse(b.0, REGION_BYTES - 1, ok), Some(InitError::Length));
        assert_eq!(
            refuse(b.0, REGION_BYTES + 4096, ok),
            Some(InitError::Length)
        );
        assert_eq!(
            refuse(unsafe { b.0.add(4) }, REGION_BYTES, ok),
            Some(InitError::Alignment)
        );
        assert_eq!(
            refuse(std::ptr::null_mut(), REGION_BYTES, ok),
            Some(InitError::Alignment)
        );
        for (i, o) in [(1, 2), (2, 1), (257, 2), (2, 257), (0, 0)] {
            assert_eq!(
                refuse(
                    b.0,
                    REGION_BYTES,
                    Init {
                        inputs: i,
                        outputs: o,
                        ..ok
                    }
                ),
                Some(InitError::Channels)
            );
        }
        assert_eq!(
            refuse(
                b.0,
                REGION_BYTES,
                Init {
                    input_lead: MAX_TIMING_FRAMES + 1,
                    ..ok
                }
            ),
            Some(InitError::Timing)
        );
        assert_eq!(
            refuse(
                b.0,
                REGION_BYTES,
                Init {
                    output_lag: u32::MAX,
                    ..ok
                }
            ),
            Some(InitError::Timing)
        );
        // Nothing was written by a refused init.
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::NotACard)
        );
    }

    #[test]
    fn layout_version_3_keeps_the_version_1_fields_in_place() {
        // The ring offsets and every version 1 field stay where version 1
        // had them, so only the version number tells the two apart.
        assert_eq!(offsets::MARK, 0);
        assert_eq!(offsets::VERSION, 8);
        assert_eq!(offsets::GENERATION, 12);
        assert_eq!(offsets::INPUTS, 16);
        assert_eq!(offsets::OUTPUTS, 20);
        assert_eq!(offsets::INSTANCE, 24);
        assert_eq!(offsets::OWNER, 32);
        assert_eq!(offsets::INPUT_HEAD, 40);
        assert_eq!(offsets::OUTPUT_HEAD, 48);
        assert_eq!(offsets::INPUT_MISSING, 56);
        assert_eq!(offsets::TARGET_SEQ, 64);
        assert_eq!(offsets::TARGET_GEN, 68);
        assert_eq!(offsets::TARGET_HOST, 72);
        assert_eq!(offsets::TARGET_FRAME, 80);
        assert_eq!(offsets::TARGET_RATIO, 88);
        assert_eq!(offsets::HEARTBEAT, 96);
        assert_eq!(offsets::CARD_SEQ, 104);
        assert_eq!(offsets::CARD_HOST, 112);
        assert_eq!(offsets::CARD_FRAME, 120);
        assert_eq!(offsets::CARD_TICKS_PER_FRAME, 128);
        const { assert!(offsets::HOST_CLOCK >= 136) };
        assert_eq!(offsets::OUTPUT_RING, 16_384);
        assert_eq!(REGION_BYTES, 16_924_672);
    }

    #[test]
    fn timing_is_read_whole_while_it_changes() {
        // Lead and lag are always published as a pair (n, n + 1000); a
        // reader must never see one without the other.
        let b = Buf::new();
        let r = unsafe { Region::init_with(b.0, REGION_BYTES, &qpc_init()) }.unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut epoch = 0u32;
                for n in 0..200_000u32 {
                    let lead = n % 1000;
                    r.publish_timing(lead, lead + 1000, epoch);
                    epoch = (epoch | 1).wrapping_add(1);
                }
                stop.store(true, Ordering::Release);
            });
            let mut last = 0;
            let mut reads = 0u64;
            while !stop.load(Ordering::Acquire) || reads < 1000 {
                if let Some(t) = r.timing().filter(|t| t.epoch != 0) {
                    assert_eq!(t.output_lag, t.input_lead + 1000, "{t:?}");
                    assert_eq!(t.epoch % 2, 0, "{t:?}");
                    assert!(t.epoch >= last || last - t.epoch > u32::MAX / 2, "{t:?}");
                    last = t.epoch;
                    reads += 1;
                }
            }
        });
    }
}
