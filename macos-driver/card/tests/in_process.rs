// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The card library against shared memory made here, set up the way the
//! plug-in sets it up (named object, `Region::init`).

use anyway_card::control::{set_channels, ControlError};
use anyway_card::{AttachError, Card};
use anyway_card_layout::{
    CardTime, ClockTarget, Reconfigured, Region, LAYOUT_VERSION, REGION_BYTES,
};
use std::ffi::CString;

/// A named shared memory object holding an initialised region, unlinked and
/// unmapped on drop (also when a test fails).
struct Plugin {
    name: CString,
    ptr: *mut u8,
    region: Region,
}

impl Plugin {
    /// `tag` keeps the name unique to the test; the pid keeps parallel runs apart.
    fn new(tag: &str) -> Plugin {
        let name = format!("/pdct-{tag}-{}", std::process::id());
        assert!(name.len() <= 31, "{name}");
        let c = CString::new(name).unwrap();
        unsafe {
            libc::shm_unlink(c.as_ptr());
            let fd = libc::shm_open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_CREAT,
                0o600 as libc::c_uint,
            );
            assert!(fd >= 0, "shm_open: {}", std::io::Error::last_os_error());
            assert_eq!(libc::ftruncate(fd, REGION_BYTES as libc::off_t), 0);
            let p = libc::mmap(
                std::ptr::null_mut(),
                REGION_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            libc::close(fd);
            assert!(p != libc::MAP_FAILED);
            let ptr = p as *mut u8;
            let region = Region::init(ptr, 2, 2, 11);
            Plugin {
                name: c,
                ptr,
                region,
            }
        }
    }

    fn name(&self) -> &str {
        self.name.to_str().unwrap()
    }

    /// Core Audio restarted: the plug-in initialises the region afresh.
    fn restart(&mut self, instance: u64) {
        self.region = unsafe { Region::init(self.ptr, 2, 2, instance) };
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, REGION_BYTES);
            libc::shm_unlink(self.name.as_ptr());
        }
    }
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}
extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}
fn now() -> u64 {
    unsafe { mach_absolute_time() }
}
fn tps() -> f64 {
    let mut tb = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut tb) };
    1e9 * tb.denom as f64 / tb.numer as f64
}

/// The card time a running plug-in would have published: frame 0 a moment ago.
fn card_running(p: &Plugin) {
    p.region.publish_card_time(CardTime {
        host_ticks: now(),
        frame: 0,
        ticks_per_frame: tps() / 48_000.0,
    });
}

fn me() -> u32 {
    std::process::id()
}

#[test]
fn not_installed() {
    assert!(matches!(
        Card::watch_named("/anyway-card-none"),
        Err(AttachError::NotInstalled)
    ));
    let msg = AttachError::NotInstalled.to_string();
    assert_eq!(
        msg,
        "The Anyway Card is not installed (run macos-driver/install.sh)."
    );
}

#[test]
fn version_mismatch() {
    let p = Plugin::new("ver");
    // The header's version field: a u32 right after the 8-byte mark.
    unsafe { (p.ptr.add(8) as *mut u32).write_volatile(1) };
    let e = Card::watch_named(p.name())
        .err()
        .expect("attached to another version");
    assert!(
        matches!(
            e,
            AttachError::Version {
                found: 1,
                expected: LAYOUT_VERSION
            }
        ),
        "{e:?}"
    );
    let msg = e.to_string();
    assert!(msg.contains("reinstall"), "{msg}");
    assert!(
        msg.contains(&LAYOUT_VERSION.to_string()) && msg.contains('1'),
        "{msg}"
    );
}

#[test]
fn wrong_size_is_refused() {
    let name = format!("/pdct-size-{}", me());
    let c = CString::new(name.clone()).unwrap();
    struct Unlink(CString);
    impl Drop for Unlink {
        fn drop(&mut self) {
            unsafe { libc::shm_unlink(self.0.as_ptr()) };
        }
    }
    unsafe {
        libc::shm_unlink(c.as_ptr());
        let fd = libc::shm_open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT,
            0o600 as libc::c_uint,
        );
        assert!(fd >= 0);
        assert_eq!(libc::ftruncate(fd, 16_384), 0);
        libc::close(fd);
    }
    let _u = Unlink(c);
    let e = Card::watch_named(&name)
        .err()
        .expect("attached to a short object");
    assert!(
        matches!(
            e,
            AttachError::Version {
                found: 0,
                expected: LAYOUT_VERSION
            }
        ),
        "{e:?}"
    );
}

#[test]
fn damaged_channel_counts_are_an_attach_error() {
    for (inputs, outputs) in [(0u32, 2u32), (2, 257), (1, 2), (u32::MAX, 2)] {
        let p = Plugin::new("dmg");
        // The header's counts: u32s after the mark (8 bytes), version and generation.
        unsafe {
            (p.ptr.add(16) as *mut u32).write_volatile(inputs);
            (p.ptr.add(20) as *mut u32).write_volatile(outputs);
        }
        let e = Card::watch_named(p.name())
            .err()
            .expect("attached to a damaged header");
        assert!(
            matches!(e, AttachError::Os(ref o) if o.kind() == std::io::ErrorKind::InvalidData),
            "{e:?}"
        );
        assert!(e.to_string().contains("channel counts"), "{e}");
        assert!(Card::own_named_as(p.name(), me()).is_err());
    }
}

#[test]
fn second_owner_is_busy_and_watchers_are_welcome() {
    let p = Plugin::new("busy");
    let first = Card::own_named_as(p.name(), me()).unwrap();
    assert!(matches!(
        Card::own_named_as(p.name(), 1),
        Err(AttachError::Busy { pid }) if pid == me()
    ));
    let watcher = Card::watch_named(p.name()).unwrap();
    assert_eq!(watcher.status().owner, Some(me()));
    let msg = AttachError::Busy { pid: 42 }.to_string();
    assert_eq!(
        msg,
        "Another program (process 42) is using the Anyway Card."
    );
    drop(first);
    assert_eq!(watcher.status().owner, None);
    let second = Card::own_named_as(p.name(), 1).unwrap();
    assert_eq!(watcher.status().owner, Some(1));
    drop(second);
}

#[test]
fn one_process_cannot_own_twice() {
    let p = Plugin::new("twice");
    let _first = Card::own_named_as(p.name(), me()).unwrap();
    assert!(matches!(
        Card::own_named_as(p.name(), me()),
        Err(AttachError::Busy { pid }) if pid == me()
    ));
}

#[test]
fn audio_both_ways() {
    let p = Plugin::new("audio");
    let card = Card::own_named_as(p.name(), me()).unwrap();
    assert_eq!(card.channels(), (2, 2));
    let g = p.region.generation();

    let input: Vec<f32> = (0..96).map(|i| i as f32 + 1.0).collect();
    card.write_input(1_000, &input).unwrap();
    let mut taken = vec![-1.0; 96];
    assert_eq!(p.region.take_input(g, 1_000, &mut taken), 0);
    assert_eq!(taken, input);

    let output: Vec<f32> = (0..96).map(|i| -(i as f32) - 1.0).collect();
    p.region.put_output(g, 2_000, &output);
    let mut read = vec![0.0; 96];
    assert_eq!(card.read_output(2_000, &mut read), Ok(48));
    assert_eq!(read, output);

    let s = card.status();
    assert_eq!((s.inputs, s.outputs, s.generation), (2, 2, 2));
    assert_eq!(
        (s.input_head, s.output_head, s.input_missing),
        (1_048, 2_048, 0)
    );
}

#[test]
fn reconfigure_then_reattach() {
    let p = Plugin::new("reconf");
    card_running(&p);
    let mut card = Card::own_named_as(p.name(), me()).unwrap();
    card.publish_clock(1.0);
    p.region.reconfigure(8, 4);
    assert_eq!(card.write_input(0, &[0.0; 4]), Err(Reconfigured));
    let mut out = [0.0; 4];
    assert_eq!(card.read_output(0, &mut out), Err(Reconfigured));
    card.reattach().unwrap();
    assert_eq!(card.channels(), (8, 4));
    card.write_input(0, &[0.5; 16]).unwrap();
    // Still the owner, and the clock can be published straight away.
    assert_eq!(p.region.owner(), Some(me()));
    assert_eq!(p.region.target(now(), tps()), None);
    card.publish_clock(1.0);
    assert!(p.region.target(now(), tps()).is_some());
}

#[test]
fn restart_then_reattach_reclaims() {
    let mut p = Plugin::new("restart");
    let mut card = Card::own_named_as(p.name(), me()).unwrap();
    // Core Audio restarted: a new instance, generation 2 again, no owner.
    p.restart(12);
    card_running(&p);
    assert_eq!(card.write_input(0, &[0.0; 4]), Err(Reconfigured));
    card.publish_clock(1.0);
    assert_eq!(p.region.target(now(), tps()), None);
    card.reattach().unwrap();
    assert_eq!(p.region.owner(), Some(me()));
    card.write_input(0, &[0.0; 4]).unwrap();
    card.publish_clock(1.0);
    assert!(p.region.target(now(), tps()).is_some());
}

#[test]
fn owner_that_lost_the_card_stops() {
    let p = Plugin::new("lost");
    card_running(&p);
    let mut card = Card::own_named_as(p.name(), me()).unwrap();
    // Another program took the card (as if this one had gone silent).
    p.region.release(me());
    // Process 1 is always alive.
    p.region.claim(1, now(), tps(), |_| true).unwrap();
    let theirs = ClockTarget {
        host_ticks: now(),
        frame: 7.0,
        ratio: 1.0,
    };
    p.region.publish_target(theirs, now());
    assert_eq!(card.write_input(0, &[0.0; 4]), Err(Reconfigured));
    assert_eq!(p.region.input_head(), 0);
    card.publish_clock(1.001);
    assert_eq!(p.region.target(now(), tps()), Some(theirs));
    assert!(matches!(card.reattach(), Err(AttachError::Busy { pid: 1 })));
}

#[test]
fn watcher_cannot_publish() {
    let p = Plugin::new("watch");
    card_running(&p);
    let watcher = Card::watch_named(p.name()).unwrap();
    watcher.publish_clock(1.0);
    watcher.publish_target(ClockTarget {
        host_ticks: now(),
        frame: 0.0,
        ratio: 1.0,
    });
    assert_eq!(p.region.target(now(), tps()), None);
    // A watcher writes no input either.
    watcher.write_input(0, &[1.0; 4]).unwrap();
    assert_eq!(p.region.input_head(), 0);
    // The owner's publish does land, on the card's line.
    let owner = Card::own_named_as(p.name(), me()).unwrap();
    owner.publish_clock(1.0);
    let t = p.region.target(now(), tps()).expect("owner published");
    assert_eq!(t.ratio, 1.0);
    assert!((t.frame - owner.frame_now()).abs() < 48_000.0, "{t:?}");
    assert!(owner.frame_now() >= t.frame);
}

#[test]
fn set_channels_rejects_out_of_range() {
    for (i, o) in [(0, 2), (2, 300), (1, 2), (2, 257)] {
        assert!(
            matches!(set_channels(i, o), Err(ControlError::BadChannels { .. })),
            "{i},{o}"
        );
    }
}

#[test]
fn revoked_memory_stops_an_owner_and_a_watcher_at_once() {
    let p = Plugin::new("revoke");
    card_running(&p);
    let mut owner = Card::own_named_as(p.name(), me()).unwrap();
    let watcher = Card::watch_named(p.name()).unwrap();
    owner.write_input(0, &[0.0; 4]).unwrap();
    // The plug-in made new memory for another user and withdrew this one.
    p.region.revoke();
    assert_eq!(owner.write_input(4, &[0.0; 4]), Err(Reconfigured));
    let mut out = [0.0; 4];
    assert_eq!(owner.read_output(0, &mut out), Err(Reconfigured));
    assert_eq!(watcher.read_output(0, &mut out), Err(Reconfigured));
    assert!(matches!(owner.reattach(), Err(AttachError::Revoked)));
    assert!(matches!(
        Card::watch_named(p.name()),
        Err(AttachError::Revoked)
    ));
    assert!(matches!(
        Card::own_named_as(p.name(), 7),
        Err(AttachError::Revoked)
    ));
}

#[test]
fn the_new_errors_say_what_happened() {
    assert_eq!(
        AttachError::NotConsoleUser.to_string(),
        "Another user is at the Mac's screen; the card goes to that user's Anyway."
    );
    assert!(AttachError::Revoked.to_string().contains("withdrew"));
}
