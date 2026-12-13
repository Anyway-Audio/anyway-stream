//! The header of the shared region.
//!
//! Layout: a 16,384-byte header, then the input ring, then the output ring,
//! each `MAX_CHANNELS * RING_FRAMES` interleaved f32 samples.
//!
//! Channel counts are guarded by `generation`: it is odd while a writer is
//! changing them, even when they are stable. Readers take the counts only if
//! the generation was the same even value before and after reading them.

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

pub const LAYOUT_VERSION: u32 = 1;
pub const SAMPLE_RATE: u32 = 48_000;
pub const RING_FRAMES: usize = 8_192;
pub const MAX_CHANNELS: u32 = 256;
pub const MIN_CHANNELS: u32 = 2;
pub const SHM_NAME: &str = "/paradiso-card";

const HEADER_BYTES: usize = 16_384;
const RING_BYTES: usize = MAX_CHANNELS as usize * RING_FRAMES * std::mem::size_of::<f32>();

/// Total size of the shared region in bytes.
pub const REGION_BYTES: usize = HEADER_BYTES + 2 * RING_BYTES;

/// "PRDSOCRD" as a little-endian u64; written last by `init`.
const MARK: u64 = u64::from_le_bytes(*b"PRDSOCRD");

#[repr(C, align(64))]
struct Header {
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
    owner: AtomicU64,
    /// Total frames the program has written into the input ring.
    input_head: AtomicU64,
    /// Total frames the plug-in has written into the output ring.
    output_head: AtomicU64,
    /// Frames lost to overrun or underrun, per direction.
    input_overruns: AtomicU64,
    output_underruns: AtomicU64,
}

const _: () = assert!(std::mem::size_of::<Header>() <= HEADER_BYTES);
const _: () = assert!(std::mem::align_of::<Header>() <= 64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// The memory is not an initialised card region.
    NotACard,
    /// The region was written with a different layout version.
    Version { found: u32, expected: u32 },
}

/// A view of the shared region. It does not own the memory.
#[derive(Clone, Copy)]
pub struct Region {
    ptr: *mut u8,
}

// SAFETY: every shared field is an atomic; the pointer is only a handle.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

/// True for a channel count the card supports.
pub fn valid_channels(n: u32) -> bool {
    (MIN_CHANNELS..=MAX_CHANNELS).contains(&n)
}

impl Region {
    fn header(&self) -> &Header {
        // SAFETY: init/open require ptr to be REGION_BYTES long, 16,384-aligned.
        unsafe { &*(self.ptr as *const Header) }
    }

    /// Writes a fresh header: version, counts, generation 2, no owner, zero heads.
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
        h.input_overruns.store(0, Ordering::Relaxed);
        h.output_underruns.store(0, Ordering::Relaxed);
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
        Ok(r)
    }

    pub fn generation(&self) -> u32 {
        self.header().generation.load(Ordering::Acquire)
    }

    /// `(inputs, outputs)`, or None while a reconfigure is in progress.
    pub fn channels(&self) -> Option<(u32, u32)> {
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
        (h.generation.load(Ordering::Relaxed) == before).then_some(counts)
    }

    pub fn instance(&self) -> u64 {
        self.header().instance.load(Ordering::Relaxed)
    }

    /// Changes the channel counts and zeroes both heads and the loss counters.
    /// Only one writer (the plug-in) may call this at a time.
    pub fn reconfigure(&self, inputs: u32, outputs: u32) {
        assert!(valid_channels(inputs) && valid_channels(outputs));
        let h = self.header();
        let g = h.generation.load(Ordering::Relaxed);
        h.generation.store(g.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        h.input_head.store(0, Ordering::Relaxed);
        h.output_head.store(0, Ordering::Relaxed);
        h.input_overruns.store(0, Ordering::Relaxed);
        h.output_underruns.store(0, Ordering::Relaxed);
        h.inputs.store(inputs, Ordering::Relaxed);
        h.outputs.store(outputs, Ordering::Relaxed);
        h.generation
            .store((g | 1).wrapping_add(1), Ordering::Release);
    }

    #[cfg(test)]
    fn set_version_for_tests(&self, v: u32) {
        self.header().version.store(v, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{alloc_zeroed, dealloc, Layout};

    struct Buf(*mut u8, Layout);
    impl Buf {
        fn new() -> Buf {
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
        r.set_version_for_tests(2);
        assert_eq!(
            unsafe { Region::open(b.0) }.err(),
            Some(OpenError::Version {
                found: 2,
                expected: 1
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
    fn valid_channels_range() {
        for n in [0, 1, 257] {
            assert!(!valid_channels(n), "{n}");
        }
        for n in [2, 3, 256] {
            assert!(valid_channels(n), "{n}");
        }
    }
}
