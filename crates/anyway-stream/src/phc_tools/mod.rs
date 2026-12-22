// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Clock tools for a card's PTP hardware clock (PHC), in the roles
//! linuxptp's `phc2sys` and `ts2phc` play, and for the system clock on a
//! PTP leader's time without one (`ptp4l -S`'s), written from the kernel's
//! interface (`linux/ptp_clock.h`, Documentation/driver-api/ptp.rst), the
//! NMEA 0183 sentence formats and the documented behaviour of those
//! programs, not from their code:
//!
//! * [`sys`]: the system clock (`CLOCK_REALTIME`) kept in step with a PHC.
//!   The offset is read with `PTP_SYS_OFFSET_PRECISE` where the card
//!   offers it, else the best (narrowest) of N `PTP_SYS_OFFSET_EXTENDED`
//!   readings, else `PTP_SYS_OFFSET`; an `anyway-ptp-servo` servo steers
//!   the system clock through `clock_adjtime`.
//! * [`gnss`]: a PHC disciplined from a GNSS receiver's pulse per second
//!   on one of the card's pins (`PTP_PIN_SETFUNC` to external timestamps,
//!   `PTP_EXTTS_REQUEST`, the events read from the clock's device), each
//!   second labelled from the receiver's NMEA RMC or ZDA ([`nmea`]).
//!   Pulse-width and spacing filters, holdover, and a clock quality that
//!   states only what is shown.
//! * [`ptp_sys`]: the system clock kept on a PTP leader's time, the
//!   engine's follower read as [`sys`] reads a card's clock; follower only.
//!
//! The cores ([`sys::SysSync`], [`gnss::GnssDiscipline`]) do no I/O, so
//! that tests feed them synthetic readings, pulses and sentences. The
//! Linux part (`run`, built on Linux only) opens the devices and drives
//! them.
//!
//! None of them serves PTP.

pub mod gnss;
pub mod nmea;
pub mod ptp_sys;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod run;

// The system-clock discipline, the leap table and the oscillator models
// moved to `anyway-clock-discipline` (shared with Anyway Clock's NTP
// daemon); they stay reachable here under their old paths.
pub use anyway_clock_discipline::{
    make_servo, make_servo_tuned, sys, utc_offset, Action, Oscillator, Recent, ServoKind,
    Timescale, Tuning, CRYSTAL_RWFM_ADEV_1S, CRYSTAL_WFM_ADEV_1S, UNMEASURED_HOLDOVER_MAX_S,
};
