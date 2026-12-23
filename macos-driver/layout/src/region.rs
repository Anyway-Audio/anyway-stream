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

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// Version 2 came with the rename to Anyway Card (the region was
/// `/anyway-card`). Version 3 came with private access: the memory has a
/// new secret name each time it is made, given only to the console user's
/// programs through the device property `pdAc` (see `access.rs`), and
/// a region can be revoked. A program of an older version finds no
/// region under the old name; a newer program asks an older plug-in for
/// `pdAc`, is told there is no such property, and says to update.
pub const LAYOUT_VERSION: u32 = 3;
pub const SAMPLE_RATE: u32 = 48_000;
pub const RING_FRAMES: usize = 8_192;
pub const MAX_CHANNELS: u32 = 256;
pub const MIN_CHANNELS: u32 = 2;

pub(crate) const HEADER_BYTES: usize = 16_384;
/// f32 sample slots in one ring.
pub(crate) const RING_SAMPLES: usize = MAX_CHANNELS as usize * RING_FRAMES;
pub(crate) const RING_BYTES: usize =
    RING_SAMPLES * std::mem::size_of::<f32>() + RING_FRAMES * std::mem::size_of::<u64>();

/// Total size of the shared region in bytes.
pub const REGION_BYTES: usize = HEADER_BYTES + 2 * RING_BYTES;

/// "PRDSOCRD" as a little-endian u64; written last by `init`.
const MARK: u64 = u64::from_le_bytes(*b"PRDSOCRD");
/// "PRDSRVKD": the mark of a region the plug-in withdrew (`revoke`).
const REVOKED: u64 = u64::from_le_bytes(*b"PRDSRVKD");

#[repr(C, align(64))]
pub(crate) struct Header {
    /// Identifies the region as a card. Written last, with release ordering.
    mark: AtomicU64,
    version: AtomicU32,
    /// Odd while the channel counts are being changed.
    generation: AtomicU32,
    inputs: AtomicU32,
    outputs: AtomicU32,
    /// Chosen by the plug-in at each load, so a program can tell restarts apart.
    instance: AtomicU64,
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
}

const _: () = assert!(std::mem::size_of::<Header>() <= HEADER_BYTES);
const _: () = assert!(std::mem::align_of::<Header>() <= 64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// The memory is not an initialised card region.
    NotACard,
    /// The region was written with a different layout version.
    Version { found: u32, expected: u32 },
    /// The plug-in withdrew this memory (it made new memory under a new
    /// name, as when another user came to the Mac's screen).
    Revoked,
}

/// A view of the shared region. It does not own the memory.
#[derive(Clone, Copy)]
pub struct Region {
    pub(crate) ptr: *mut u8,
}

// SAFETY: every shared field is an atomic; the pointer is only a handle.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

/// True for a channel count the card supports.
pub fn valid_channels(n: u32) -> bool {
    (MIN_CHANNELS..=MAX_CHANNELS).contains(&n)
}

impl Region {
    pub(crate) fn header(&self) -> &Header {
        // SAFETY: init/open require ptr to be REGION_BYTES long, 64-aligned.
        unsafe { &*(self.ptr as *const Header) }
    }

    /// Writes a fresh header: version, counts, generation 2, no owner, zero
    /// heads, no clock target and a zeroed card time.
    ///
    /// # Safety
    /// `ptr` must point to `REGION_BYTES` of writable memory, aligned to at
    /// least 64 bytes, that stays mapped for as long as the returned value or
    /// any copy of it is used.
    pub unsafe fn init(ptr: *mut u8, inputs: u32, outputs: u32, instance: u64) -> Region {
        assert!(valid_channels(inputs) && valid_channels(outputs));
        let r = Region { ptr };
        let h = r.header();
        h.mark.store(0, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        h.version.store(LAYOUT_VERSION, Ordering::Relaxed);
        h.generation.store(2, Ordering::Relaxed);
        h.inputs.store(inputs, Ordering::Relaxed);
        h.outputs.store(outputs, Ordering::Relaxed);
        h.instance.store(instance, Ordering::Relaxed);
        h.owner.store(0, Ordering::Relaxed);
        h.input_head.store(0, Ordering::Relaxed);
        h.output_head.store(0, Ordering::Relaxed);
        h.input_missing.store(0, Ordering::Relaxed);
        r.clear_clock();
        r.clear_rings();
        h.mark.store(MARK, Ordering::Release);
        r
    }

    /// Checks the mark and version of memory that `init` filled in.
    ///
    /// # Safety
    /// Same requirements on `ptr` as `init`.
    pub unsafe fn open(ptr: *mut u8) -> Result<Region, OpenError> {
        let r = Region { ptr };
        let h = r.header();
        match h.mark.load(Ordering::Acquire) {
            MARK => {}
            REVOKED => return Err(OpenError::Revoked),
            _ => return Err(OpenError::NotACard),
        }
        let found = h.version.load(Ordering::Relaxed);
        if found != LAYOUT_VERSION {
            return Err(OpenError::Version {
                found,
                expected: LAYOUT_VERSION,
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
        Region { ptr }
    }

    /// Withdraws the region: its mark says revoked, its instance changes,
    /// its owner and clock target go and its channel counts read as being
    /// changed, so every check an attached program makes says the card
    /// changed. Only the plug-in calls this, on memory it stops using.
    pub fn revoke(&self) {
        let h = self.header();
        h.mark.store(REVOKED, Ordering::Release);
        let g = h.generation.load(Ordering::Relaxed);
        h.generation.store(g | 1, Ordering::Release);
        h.instance.fetch_xor(u64::MAX, Ordering::AcqRel);
        h.owner.store(0, Ordering::Release);
        self.clear_target();
        fence(Ordering::SeqCst);
    }

    /// True once the plug-in withdrew the region.
    pub fn revoked(&self) -> bool {
        self.header().mark.load(Ordering::Acquire) == REVOKED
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
    fn set_version_for_tests(&self, v: u32) {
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
        r.set_version_for_tests(1);
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::Version {
                found: 1,
                expected: LAYOUT_VERSION
            })
        );
    }

    #[test]
    fn this_layout_is_version_3() {
        assert_eq!(LAYOUT_VERSION, 3);
    }

    #[test]
    fn a_revoked_region_says_so_and_does_not_open() {
        let b = Buf::new();
        let r = unsafe { Region::init(b.0, 2, 2, 7) };
        assert!(!r.revoked());
        r.claim(100, 1, 24e6, |_| true).unwrap();
        r.revoke();
        assert!(r.revoked());
        assert_eq!(unsafe { Region::open(b.0) }.err(), Some(OpenError::Revoked));
        // Every check an attached program makes now says it changed.
        assert_ne!(r.instance(), 7);
        assert_eq!(r.owner(), None);
        assert_eq!(r.channels(), None);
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
