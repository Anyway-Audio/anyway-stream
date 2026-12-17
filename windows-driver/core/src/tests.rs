// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use paradiso_card_layout::{Region, FLAG_KERNEL_CLAIM, HOST_CLOCK_QPC};
use std::alloc::{alloc_zeroed, dealloc, Layout};

struct Buf(*mut u8, Layout);
impl Buf {
    fn new() -> Buf {
        let layout = Layout::from_size_align(REGION_BYTES, 4096).unwrap();
        Buf(unsafe { alloc_zeroed(layout) }, layout)
    }
}
impl Drop for Buf {
    fn drop(&mut self) {
        unsafe { dealloc(self.0, self.1) }
    }
}

fn attach(b: &Buf, inputs: u32, outputs: u32) -> (Box<KernelView>, Region) {
    let init = Init {
        inputs,
        outputs,
        instance: 1,
        host_clock: HOST_CLOCK_QPC,
        input_lead: 144,
        ticks_per_second: 10_000_000,
        output_lag: 144,
        flags: FLAG_KERNEL_CLAIM,
        owner: 0,
    };
    let mut view = std::mem::MaybeUninit::<KernelView>::uninit();
    assert_eq!(
        unsafe { pk_attach_init(view.as_mut_ptr(), b.0, REGION_BYTES, &init) },
        0
    );
    // Not a card until published: what a refused ATTACH leaves.
    assert_eq!(
        unsafe { Region::open_with_clock(b.0, HOST_CLOCK_QPC) }.err(),
        Some(paradiso_card_layout::OpenError::NotACard)
    );
    unsafe { pk_attach_publish(view.as_ptr()) };
    let owner = unsafe { Region::open_with_clock(b.0, HOST_CLOCK_QPC) }.unwrap();
    (Box::new(unsafe { view.assume_init() }), owner)
}

#[test]
fn attach_refusals_have_their_codes() {
    let b = Buf::new();
    let mut init = Init {
        inputs: 2,
        outputs: 2,
        instance: 1,
        host_clock: HOST_CLOCK_QPC,
        input_lead: 0,
        ticks_per_second: 1,
        output_lag: 0,
        flags: 0,
        owner: 0,
    };
    let mut view = std::mem::MaybeUninit::<KernelView>::uninit();
    let v = view.as_mut_ptr();
    unsafe {
        assert_eq!(pk_attach_init(v, b.0, REGION_BYTES - 4096, &init), 1);
        assert_eq!(pk_attach_init(v, b.0.add(8), REGION_BYTES, &init), 2);
        init.inputs = 300;
        assert_eq!(pk_attach_init(v, b.0, REGION_BYTES, &init), 3);
        init.inputs = 2;
        init.output_lag = 100_000;
        assert_eq!(pk_attach_init(v, b.0, REGION_BYTES, &init), 4);
        assert_eq!(pk_attach_init(v, b.0, REGION_BYTES, std::ptr::null()), 1);
    }
}

#[test]
fn float_is_bit_exact_both_ways() {
    let b = Buf::new();
    let (mut view, owner) = attach(&b, 2, 2);
    let g = owner.generation();
    // 1,000 frames of distinct values, some above full scale.
    let src: Vec<f32> = (0..2_000).map(|i| (i as f32 - 1_000.0) / 700.0).collect();
    let bytes: Vec<u8> = src.iter().flat_map(|x| x.to_le_bytes()).collect();
    unsafe { pk_render(&mut *view, 500, bytes.as_ptr(), 1_000, PK_FORMAT_FLOAT32, 2) };
    let mut out = vec![0.0f32; 2_000];
    assert_eq!(owner.take_output(g, 500, &mut out), Ok(1_000));
    assert_eq!(out, src);

    owner.put_input(g, 9_000, &src).unwrap();
    let mut cap = vec![0u8; 8_000];
    let missing = unsafe {
        pk_capture(
            &mut *view,
            9_000,
            cap.as_mut_ptr(),
            1_000,
            PK_FORMAT_FLOAT32,
            2,
        )
    };
    assert_eq!(missing, 0);
    let got: Vec<f32> = cap
        .chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(got, src);
}

#[test]
fn integer_formats_convert_and_clamp() {
    let b = Buf::new();
    let (mut view, owner) = attach(&b, 2, 2);
    let g = owner.generation();
    let input = [0.5f32, -0.5, 1.5, -1.5, 0.0, 1.0 / 8_388_608.0];
    owner.put_input(g, 0, &input).unwrap();
    let mut cap = vec![0u8; 3 * 2 * 4];
    unsafe { pk_capture(&mut *view, 0, cap.as_mut_ptr(), 3, PK_FORMAT_PCM24_IN_32, 2) };
    let w: Vec<i32> = cap
        .chunks(4)
        .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(
        w,
        [
            4_194_304 << 8,
            -4_194_304 << 8,
            8_388_607 << 8,
            -8_388_608 << 8,
            0,
            1 << 8
        ]
    );
    let mut cap16 = vec![0u8; 3 * 2 * 2];
    unsafe { pk_capture(&mut *view, 0, cap16.as_mut_ptr(), 3, PK_FORMAT_PCM16, 2) };
    let w: Vec<i16> = cap16
        .chunks(2)
        .map(|c| i16::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(w, [16_384, -16_384, 32_767, -32_768, 0, 0]);

    // Render: PCM24 and PCM16 come out exact in f32.
    let pcm24: Vec<u8> = [8_388_607i32 << 8, -8_388_608 << 8, (3 << 8) | 0x7F, 0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    unsafe { pk_render(&mut *view, 100, pcm24.as_ptr(), 2, PK_FORMAT_PCM24_IN_32, 2) };
    let mut out = [9.0f32; 4];
    assert_eq!(owner.take_output(g, 100, &mut out), Ok(2));
    assert_eq!(
        out,
        [8_388_607.0 / 8_388_608.0, -1.0, 3.0 / 8_388_608.0, 0.0]
    );
    let pcm16: Vec<u8> = [32_767i16, -32_768]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    unsafe { pk_render(&mut *view, 200, pcm16.as_ptr(), 1, PK_FORMAT_PCM16, 2) };
    let mut out = [9.0f32; 2];
    assert_eq!(owner.take_output(g, 200, &mut out), Ok(1));
    assert_eq!(out, [32_767.0 / 32_768.0, -1.0]);
}

#[test]
fn channel_counts_that_differ_drop_or_pad() {
    let b = Buf::new();
    let (mut view, owner) = attach(&b, 4, 4);
    let g = owner.generation();
    // A 2-channel stream into a 4-channel ring: channels 2 and 3 are 0.
    let src: Vec<u8> = [0.25f32, -0.25]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    unsafe { pk_render(&mut *view, 0, src.as_ptr(), 1, PK_FORMAT_FLOAT32, 2) };
    let mut out = [9.0f32; 4];
    owner.take_output(g, 0, &mut out).unwrap();
    assert_eq!(out, [0.25, -0.25, 0.0, 0.0]);
    // A 6-channel capture from a 4-channel ring: channels 4 and 5 are 0.
    owner.put_input(g, 0, &[0.1, 0.2, 0.3, 0.4]).unwrap();
    let mut cap = vec![0xFFu8; 6 * 4];
    unsafe { pk_capture(&mut *view, 0, cap.as_mut_ptr(), 1, PK_FORMAT_FLOAT32, 6) };
    let got: Vec<f32> = cap
        .chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(got, [0.1, 0.2, 0.3, 0.4, 0.0, 0.0]);
}

#[test]
fn no_owner_means_silence_and_discard() {
    let mut cap = vec![0xAAu8; 64];
    let missing = unsafe {
        pk_capture(
            std::ptr::null_mut(),
            0,
            cap.as_mut_ptr(),
            8,
            PK_FORMAT_FLOAT32,
            2,
        )
    };
    assert_eq!(missing, 0);
    assert!(cap.iter().all(|&b| b == 0));
    unsafe {
        pk_render(
            std::ptr::null_mut(),
            0,
            cap.as_ptr(),
            8,
            PK_FORMAT_FLOAT32,
            2,
        )
    };
}

#[test]
fn many_channels_cross_chunks() {
    let b = Buf::new();
    let (mut view, owner) = attach(&b, 256, 256);
    let g = owner.generation();
    let src: Vec<f32> = (0..256 * 7).map(|i| i as f32 / 4096.0).collect();
    let bytes: Vec<u8> = src.iter().flat_map(|x| x.to_le_bytes()).collect();
    unsafe { pk_render(&mut *view, 42, bytes.as_ptr(), 7, PK_FORMAT_FLOAT32, 256) };
    let mut out = vec![0.0f32; 256 * 7];
    assert_eq!(owner.take_output(g, 42, &mut out), Ok(7));
    assert_eq!(out, src);
}

#[test]
fn line_conversions_agree() {
    let t = CardTime {
        host_ticks: 1_000_000_000_000,
        frame: 48_000 * 3_600,
        ticks_per_frame: 10_000_000.0 / 48_000.0 / 1.0001,
    };
    for f in [
        t.frame as i64,
        t.frame as i64 + 1,
        t.frame as i64 + 480_000,
        t.frame as i64 - 1,
    ] {
        let q = unsafe { pk_qpc_at(&t, f) };
        assert_eq!(unsafe { pk_frame_at(&t, q as u64) }, f, "frame {f}");
        assert_eq!(unsafe { pk_frame_at(&t, q as u64 - 1) }, f - 1, "frame {f}");
    }
    assert_eq!(floor_i64(-0.5), -1);
    assert_eq!(floor_i64(f64::NAN), 0);
    assert_eq!(ceil_i64(0.1), 1);
    assert_eq!(ceil_i64(-0.1), 0);
}

#[test]
fn clock_steps_toward_the_owners_target() {
    let b = Buf::new();
    let (view, owner) = attach(&b, 2, 2);
    let mut clock = std::mem::MaybeUninit::<CardClock>::uninit();
    unsafe { pk_clock_init(clock.as_mut_ptr(), 0, 10_000_000) };
    let mut t = CardTime {
        host_ticks: 0,
        frame: 0,
        ticks_per_frame: 0.0,
    };
    owner.publish_target(
        paradiso_card_layout::ClockTarget {
            host_ticks: 0,
            frame: 0.0,
            ratio: 1.0005,
        },
        0,
    );
    let mut now = 0;
    for _ in 0..200 {
        now += 1_000_000;
        // Keep the owner's heartbeat fresh.
        owner.publish_target(
            paradiso_card_layout::ClockTarget {
                host_ticks: now,
                frame: t.frame_at(now),
                ratio: 1.0005,
            },
            now,
        );
        unsafe { pk_clock_advance(clock.as_mut_ptr(), now, &*view, 10_000_000, &mut t) };
    }
    let ppm = (10_000_000.0 / (48_000.0 * t.ticks_per_frame) - 1.0) * 1e6;
    assert!((ppm - 500.0).abs() < 0.5, "{ppm}");
}

/// Every `#define PK_<NAME> <number>` in `../src/layout.h`.
fn header_defines() -> std::collections::HashMap<String, i64> {
    let text = include_str!("../../src/layout.h");
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next()? == "#define").then_some(())?;
            let name = w.next()?;
            let value = w.next()?.parse().ok()?;
            name.starts_with("PK_").then(|| (name.to_string(), value))
        })
        .collect()
}

#[test]
fn the_c_header_agrees_with_the_layout_crate() {
    use paradiso_card_layout as l;
    use paradiso_card_layout::offsets as o;
    let d = header_defines();
    let want: &[(&str, i64)] = &[
        ("PK_LAYOUT_VERSION", l::LAYOUT_VERSION as i64),
        ("PK_SAMPLE_RATE", l::SAMPLE_RATE as i64),
        ("PK_RING_FRAMES", l::RING_FRAMES as i64),
        ("PK_MIN_CHANNELS", l::MIN_CHANNELS as i64),
        ("PK_MAX_CHANNELS", l::MAX_CHANNELS as i64),
        ("PK_MAX_TIMING_FRAMES", l::MAX_TIMING_FRAMES as i64),
        ("PK_REGION_BYTES", l::REGION_BYTES as i64),
        ("PK_HEADER_BYTES", o::OUTPUT_RING as i64),
        ("PK_HOST_CLOCK_MACH", l::HOST_CLOCK_MACH as i64),
        ("PK_HOST_CLOCK_QPC", l::HOST_CLOCK_QPC as i64),
        ("PK_FLAG_KERNEL_CLAIM", l::FLAG_KERNEL_CLAIM as i64),
        ("PK_FORMAT_FLOAT32", PK_FORMAT_FLOAT32 as i64),
        ("PK_FORMAT_PCM24_IN_32", PK_FORMAT_PCM24_IN_32 as i64),
        ("PK_FORMAT_PCM16", PK_FORMAT_PCM16 as i64),
        ("PK_CLOCK_BYTES", size_of::<CardClock>() as i64),
        ("PK_CARD_TIME_BYTES", size_of::<CardTime>() as i64),
        ("PK_INIT_BYTES", size_of::<Init>() as i64),
        ("PK_VIEW_BYTES", KERNEL_VIEW_BYTES as i64),
        ("PK_OFF_MARK", o::MARK as i64),
        ("PK_OFF_VERSION", o::VERSION as i64),
        ("PK_OFF_GENERATION", o::GENERATION as i64),
        ("PK_OFF_INPUTS", o::INPUTS as i64),
        ("PK_OFF_OUTPUTS", o::OUTPUTS as i64),
        ("PK_OFF_INSTANCE", o::INSTANCE as i64),
        ("PK_OFF_OWNER", o::OWNER as i64),
        ("PK_OFF_INPUT_HEAD", o::INPUT_HEAD as i64),
        ("PK_OFF_OUTPUT_HEAD", o::OUTPUT_HEAD as i64),
        ("PK_OFF_INPUT_MISSING", o::INPUT_MISSING as i64),
        ("PK_OFF_TARGET_SEQ", o::TARGET_SEQ as i64),
        ("PK_OFF_TARGET_GEN", o::TARGET_GEN as i64),
        ("PK_OFF_TARGET_HOST", o::TARGET_HOST as i64),
        ("PK_OFF_TARGET_FRAME", o::TARGET_FRAME as i64),
        ("PK_OFF_TARGET_RATIO", o::TARGET_RATIO as i64),
        ("PK_OFF_HEARTBEAT", o::HEARTBEAT as i64),
        ("PK_OFF_CARD_SEQ", o::CARD_SEQ as i64),
        ("PK_OFF_CARD_HOST", o::CARD_HOST as i64),
        ("PK_OFF_CARD_FRAME", o::CARD_FRAME as i64),
        (
            "PK_OFF_CARD_TICKS_PER_FRAME",
            o::CARD_TICKS_PER_FRAME as i64,
        ),
        ("PK_OFF_HOST_CLOCK", o::HOST_CLOCK as i64),
        ("PK_OFF_SAMPLE_RATE", o::SAMPLE_RATE as i64),
        ("PK_OFF_TICKS_PER_SECOND", o::TICKS_PER_SECOND as i64),
        ("PK_OFF_RING_FRAMES", o::RING_FRAMES as i64),
        ("PK_OFF_MAX_CHANNELS", o::MAX_CHANNELS as i64),
        ("PK_OFF_INPUT_LEAD", o::INPUT_LEAD as i64),
        ("PK_OFF_OUTPUT_LAG", o::OUTPUT_LAG as i64),
        ("PK_OFF_TIMING_EPOCH", o::TIMING_EPOCH as i64),
        ("PK_OFF_FLAGS", o::FLAGS as i64),
        ("PK_OFF_LATE_TICKS", o::LATE_TICKS as i64),
        ("PK_OFF_OUTPUT_RING", o::OUTPUT_RING as i64),
        ("PK_OFF_INPUT_RING", o::INPUT_RING as i64),
        ("PK_OFF_RING_STAMPS", o::RING_STAMPS as i64),
        ("PK_RING_BYTES", o::RING_BYTES as i64),
    ];
    for (name, value) in want {
        assert_eq!(d.get(*name), Some(value), "{name}");
    }
    // And the header defines nothing this test does not know about.
    assert_eq!(d.len(), want.len(), "{:?}", d.keys().collect::<Vec<_>>());
}
