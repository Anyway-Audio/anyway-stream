// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The Windows sound card's Rust core, linked into `AnywayCard.sys` as a
//! static library (design note §1.5, §8 items 2, 3 and 6).
//!
//! It wraps the layout crate's `CardClock` and `KernelView` (built
//! `no_std`) behind a small `extern "C"` surface for the C shell
//! (`../src/layout.h` declares it), and converts between the ACX packet
//! formats and the f32 rings. Every function here runs at DISPATCH_LEVEL
//! or below: none locks, allocates, makes a system call or panics.
//!
//! Panic freedom is checked at link time: the panic handler calls
//! `anyway_rust_panic`, which nothing defines. If any panic path survives
//! optimisation, the driver fails to link (and the Linux CI's `nm` check
//! of the release staticlib fails). Stack frames stay below one page, so
//! no stack probe (`__chkstk`) is emitted.

#![cfg_attr(not(test), no_std)]

use core::mem::size_of;
use core::ptr;

use anyway_card_layout::{
    CardClock, CardTime, Init, InitError, KernelView, KERNEL_VIEW_BYTES, REGION_BYTES,
};

mod slot;
pub use slot::*;

/// IEEE float, 32 bits.
pub const PK_FORMAT_FLOAT32: u32 = 0;
/// PCM, 24 valid bits in a 32-bit container.
pub const PK_FORMAT_PCM24_IN_32: u32 = 1;
/// PCM, 16 bits.
pub const PK_FORMAT_PCM16: u32 = 2;

/// Size the C side reserves for a `CardClock`.
pub const PK_CLOCK_BYTES: usize = 40;
/// Size of `PK_SLOT` (x64).
pub const PK_SLOT_BYTES: usize = 16;
const _: () = assert!(size_of::<CardClock>() == PK_CLOCK_BYTES);
const _: () = assert!(size_of::<CardTime>() == 24);
const _: () = assert!(size_of::<Init>() == 48);
const _: () = assert!(KERNEL_VIEW_BYTES == 48);
const _: () = assert!(REGION_BYTES == 16_924_672);
const _: () = assert!(size_of::<Slot>() == PK_SLOT_BYTES);

/// f32 samples converted per step; keeps every stack frame well below a
/// page (2 KiB here).
const CHUNK: usize = 512;

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    extern "C" {
        // Deliberately defined nowhere: see the crate notes.
        fn anyway_rust_panic() -> !;
    }
    unsafe { anyway_rust_panic() }
}

/// Starts a clock at frame 0 at `now`, running at 48 kHz on a host clock of
/// `ticks_per_second` (QPC frequency; 0 is taken as 1).
///
/// # Safety
/// `clock` points to `PK_CLOCK_BYTES` of writable memory aligned to 8.
#[no_mangle]
pub unsafe extern "C" fn pk_clock_init(clock: *mut CardClock, now: u64, ticks_per_second: u64) {
    if clock.is_null() {
        return;
    }
    ptr::write(clock, CardClock::new(now, ticks_per_second.max(1) as f64));
}

/// Steps the clock to `now` toward the target the attached owner
/// publishes (`view` may be null: no owner, so no target) and writes the
/// latest zero timestamp to `out`.
///
/// # Safety
/// `clock` was set up by `pk_clock_init`; `view`, if not null, by
/// `pk_attach_init` over memory still mapped; `out` is writable.
#[no_mangle]
pub unsafe extern "C" fn pk_clock_advance(
    clock: *mut CardClock,
    now: u64,
    view: *const KernelView,
    ticks_per_second: u64,
    out: *mut CardTime,
) {
    let (Some(clock), Some(out)) = (clock.as_mut(), out.as_mut()) else {
        return;
    };
    let target = match view.as_ref() {
        Some(v) => v.target_at(now, ticks_per_second.max(1) as f64),
        None => None,
    };
    *out = clock.advance(now, target);
}

/// `floor(x)` as an integer, saturating; 0 for NaN.
fn floor_i64(x: f64) -> i64 {
    let i = x as i64;
    if (i as f64) > x {
        i.saturating_sub(1)
    } else {
        i
    }
}

/// `ceil(x)` as an integer, saturating; 0 for NaN.
fn ceil_i64(x: f64) -> i64 {
    let i = x as i64;
    if (i as f64) < x {
        i.saturating_add(1)
    } else {
        i
    }
}

/// The card frame at host time `qpc` on the line of zero timestamp `t`,
/// rounded down.
///
/// # Safety
/// `t` points to a `CardTime`.
#[no_mangle]
pub unsafe extern "C" fn pk_frame_at(t: *const CardTime, qpc: u64) -> i64 {
    match t.as_ref() {
        Some(t) => floor_i64(t.frame_at(qpc)),
        None => 0,
    }
}

/// The first host time at which the line of `t` reaches `frame` (rounded
/// up to a whole tick).
///
/// # Safety
/// `t` points to a `CardTime`.
#[no_mangle]
pub unsafe extern "C" fn pk_qpc_at(t: *const CardTime, frame: i64) -> i64 {
    let Some(t) = t.as_ref() else {
        return 0;
    };
    let frames = frame as f64 - t.frame as f64;
    (t.host_ticks as i64).saturating_add(ceil_i64(frames * t.ticks_per_frame))
}

/// Writes a fresh header into the attached region and fills in `view`,
/// but not the region's mark: an owner's open still refuses the region
/// (`NotACard`) until `pk_attach_publish`, which the driver calls only once
/// the ATTACH is kept. A refused ATTACH therefore never looks like a card.
/// Returns 0, or 1 (length), 2 (alignment), 3 (channels), 4 (timing).
///
/// # Safety
/// `view` and `init` point to the structures `layout.h` describes; `base`
/// points to `len` bytes of writable memory that stays mapped while the
/// view is used.
#[no_mangle]
pub unsafe extern "C" fn pk_attach_init(
    view: *mut KernelView,
    base: *mut u8,
    len: usize,
    init: *const Init,
) -> i32 {
    let (Some(init), false) = (init.as_ref(), view.is_null()) else {
        return 1;
    };
    match KernelView::init_unpublished(base, len, init) {
        Ok(v) => {
            ptr::write(view, v);
            0
        }
        Err(InitError::Length) => 1,
        Err(InitError::Alignment) => 2,
        Err(InitError::Channels) => 3,
        Err(InitError::Timing) => 4,
    }
}

/// Stores the region's mark (release): the owner's open now sees the
/// header `pk_attach_init` wrote.
///
/// # Safety
/// `view` is null or a view `pk_attach_init` filled in, whose region is
/// still mapped.
#[no_mangle]
pub unsafe extern "C" fn pk_attach_publish(view: *const KernelView) {
    if let Some(v) = view.as_ref() {
        v.publish();
    }
}

/// Publishes the card time into the attached region.
///
/// # Safety
/// As `pk_clock_advance`; `t` points to a `CardTime`.
#[no_mangle]
pub unsafe extern "C" fn pk_publish_card_time(view: *mut KernelView, t: *const CardTime) {
    if let (Some(v), Some(t)) = (view.as_mut(), t.as_ref()) {
        v.publish_card_time(*t);
    }
}

/// Stores the late-tick count and the owner's process id.
///
/// # Safety
/// As `pk_clock_advance`.
#[no_mangle]
pub unsafe extern "C" fn pk_publish_status(view: *const KernelView, late_ticks: u64, owner: u64) {
    if let Some(v) = view.as_ref() {
        v.set_late_ticks(late_ticks);
        v.set_owner(owner);
    }
}

/// Publishes the input lead and output lag (and bumps the epoch).
///
/// # Safety
/// As `pk_clock_advance`.
#[no_mangle]
pub unsafe extern "C" fn pk_publish_timing(
    view: *mut KernelView,
    input_lead: u32,
    output_lag: u32,
) {
    if let Some(v) = view.as_mut() {
        v.publish_timing(input_lead, output_lag);
    }
}

/// Input frames the attached owner had not written in time, since attach.
///
/// # Safety
/// As `pk_clock_advance`.
#[no_mangle]
pub unsafe extern "C" fn pk_input_missing(view: *const KernelView) -> u64 {
    view.as_ref().map_or(0, |v| v.input_missing())
}

fn bytes_per_sample(format: u32) -> usize {
    if format == PK_FORMAT_PCM16 {
        2
    } else {
        4
    }
}

/// `N` bytes at `at` in `bytes`, if all there.
fn bytes_at<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

/// One sample of `format` at `at` in `bytes`, as f32 (0.0 if out of range).
fn read_sample(bytes: &[u8], at: usize, format: u32) -> f32 {
    match format {
        PK_FORMAT_PCM16 => {
            bytes_at::<2>(bytes, at).map_or(0.0, |b| i16::from_le_bytes(b) as f32 / 32_768.0)
        }
        PK_FORMAT_FLOAT32 => bytes_at::<4>(bytes, at).map_or(0.0, f32::from_le_bytes),
        // 24 valid bits in the top three bytes; the low byte is dropped so a
        // stray low byte cannot change the value.
        _ => bytes_at::<4>(bytes, at)
            .map_or(0.0, |b| (i32::from_le_bytes(b) >> 8) as f32 / 8_388_608.0),
    }
}

/// Round half away from zero to an integer in `[lo, hi]`.
fn quantise(x: f32, scale: f32, lo: i32, hi: i32) -> i32 {
    let y = x * scale;
    let r = (y + 0.5f32.copysign(y)) as i32; // saturating cast; NaN -> 0
    r.clamp(lo, hi)
}

/// Writes `x` as one sample of `format` at `at` in `bytes`. Float is
/// written as is (the ring's reader already mapped NaN/Inf to 0); integer
/// formats clamp to full scale.
fn write_sample(bytes: &mut [u8], at: usize, format: u32, x: f32) {
    let mut put = |w: &[u8]| {
        if let Some(b) = at
            .checked_add(w.len())
            .and_then(|end| bytes.get_mut(at..end))
        {
            for (d, s) in b.iter_mut().zip(w) {
                *d = *s;
            }
        }
    };
    match format {
        PK_FORMAT_PCM16 => put(&(quantise(x, 32_768.0, -32_768, 32_767) as i16).to_le_bytes()),
        PK_FORMAT_FLOAT32 => put(&x.to_le_bytes()),
        _ => put(&(quantise(x, 8_388_608.0, -8_388_608, 8_388_607) << 8).to_le_bytes()),
    }
}

/// Render: `frames` frames of `channels` channels in `format` at `src` go
/// into the output ring from card frame `frame`. Channels beyond the
/// ring's count are dropped; ring channels beyond the stream's are 0.0.
/// With no owner (`view` null) the audio is discarded.
///
/// # Safety
/// `view` as in `pk_clock_advance`; `src` points to `frames * channels *`
/// (2 or 4) readable bytes.
#[no_mangle]
pub unsafe extern "C" fn pk_render(
    view: *mut KernelView,
    frame: u64,
    src: *const u8,
    frames: u32,
    format: u32,
    channels: u32,
) {
    let Some(v) = view.as_mut() else {
        return;
    };
    if src.is_null() || channels == 0 || format > PK_FORMAT_PCM16 {
        return;
    }
    let (_, ring_ch) = v.channels();
    let ring_ch = ring_ch as usize;
    let ch = channels as usize;
    let bps = bytes_per_sample(format);
    let total = frames as usize;
    let bytes = core::slice::from_raw_parts(src, total * ch * bps);
    let Some(per) = CHUNK.checked_div(ring_ch).filter(|&n| n > 0) else {
        return;
    };
    let mut buf = [0.0f32; CHUNK];
    let mut done = 0;
    while done < total {
        let n = per.min(total - done);
        for i in 0..n {
            for c in 0..ring_ch {
                let x = if c < ch {
                    read_sample(bytes, ((done + i) * ch + c) * bps, format)
                } else {
                    0.0
                };
                if let Some(slot) = buf.get_mut(i * ring_ch + c) {
                    *slot = x;
                }
            }
        }
        if let Some(samples) = buf.get(..n * ring_ch) {
            v.put_output_at(frame.wrapping_add(done as u64), samples);
        }
        done += n;
    }
}

/// Capture: fills `frames` frames of `channels` channels in `format` at
/// `dst` from the input ring, card frames from `frame`. Frames the owner
/// had not written, and everything when no owner is attached (`view`
/// null), are silence. Returns the frames missing from the ring.
///
/// # Safety
/// `view` as in `pk_clock_advance`; `dst` points to `frames * channels *`
/// (2 or 4) writable bytes.
#[no_mangle]
pub unsafe extern "C" fn pk_capture(
    view: *mut KernelView,
    frame: u64,
    dst: *mut u8,
    frames: u32,
    format: u32,
    channels: u32,
) -> u32 {
    if dst.is_null() || channels == 0 || format > PK_FORMAT_PCM16 {
        return 0;
    }
    let ch = channels as usize;
    let bps = bytes_per_sample(format);
    let total = frames as usize;
    let bytes = core::slice::from_raw_parts_mut(dst, total * ch * bps);
    let Some(v) = view.as_mut() else {
        bytes.fill(0);
        return 0;
    };
    let (ring_ch, _) = v.channels();
    let ring_ch = ring_ch as usize;
    let Some(per) = CHUNK.checked_div(ring_ch).filter(|&n| n > 0) else {
        bytes.fill(0);
        return 0;
    };
    let mut buf = [0.0f32; CHUNK];
    let mut missing = 0usize;
    let mut done = 0;
    while done < total {
        let n = per.min(total - done);
        if let Some(samples) = buf.get_mut(..n * ring_ch) {
            missing += v.take_input_at(frame.wrapping_add(done as u64), samples);
        }
        for i in 0..n {
            for c in 0..ch {
                let x = if c < ring_ch {
                    buf.get(i * ring_ch + c).copied().unwrap_or(0.0)
                } else {
                    0.0
                };
                write_sample(bytes, ((done + i) * ch + c) * bps, format, x);
            }
        }
        done += n;
    }
    missing as u32
}

#[cfg(test)]
mod tests;
