<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# anyway-ptp-servo

PTP clock servos with no I/O. They take measured offsets and say how to
steer the local clock: what frequency to set, and when to step. Part of
[Anyway Audio](https://anyway.audio). Anyway Stream's `anyway phc` tools
use it.

- `Servo`: the one trait. A `Sample` goes in (when it was taken, the
  offset from the leader, the path delay if any, and which kind of clock
  made the stamps). A `Decision` comes out: a frequency in ppb, and a step
  when the state is `Jump`. When samples stop, `enter_holdover` and
  `uncertainty` take over.
- `KalmanServo`: the default. A two-state (offset, frequency) Kalman
  filter that estimates its noise online, gates outliers, and gives a
  bound on its error that grows in holdover.
- `AdaptiveServo`: a bank of two-state Kalman filters, from an OCXO's
  wander to a hot Raspberry Pi's, steering from whichever has lately
  predicted the readings best: no oscillator model to give. `anyway phc
  sys`'s default.
- `PiServo`: a proportional-integral servo. It is meant to behave as
  linuxptp's `pi` servo does with its defaults. It is written from that
  servo's documented options (ptp4l(8)), not from its code, and is the
  control for A-B-A comparisons.
- `DelayFilter` and `Exchange`: from the four timestamps of IEEE 1588-2019
  11.3 to a `Sample`, through a moving median of the path delay.

Without the default `std` feature the crate is `no_std` and does not
allocate: the trait, both servos and the delay filter. With `std` you
also get the simulator (`sim`), the figures of merit (`metrics`), the
replay of recorded ptp4l, ts2phc, phc2sys and `anyway phc sys` logs
(`replay`), a system clock modelled from the bench's logs (`bench`), and
the `anyway-servo` tool that runs them.

## Sign conventions

- `offset_ns` is local time minus leader time, positive when the local
  clock is ahead (IEEE 1588-2019 offsetFromMaster).
- `Decision::freq_ppb` is the frequency adjustment to set, positive to run
  faster: what goes to `clock_adjtime` as it is. ptp4l prints the opposite
  sign.
- `Decision::step_ns` is what to add to the clock.

## Results

[RESULTS.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/crates/anyway-ptp-servo/RESULTS.md)
compares the two servos on simulated clocks and networks. Those figures
are simulated, not measured.

## Licence

AGPL-3.0-or-later, with commercial exceptions available; see
[COMMERCIAL.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/COMMERCIAL.md).
