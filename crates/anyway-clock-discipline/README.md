<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# anyway-clock-discipline

The system clock kept in step with a reference, written once for every
Anyway program that steers a clock. Part of
[Anyway Audio](https://anyway.audio).

- `sys::SysSync`: readings of a reference against the system clock go in
  (a PHC, a PTP follower's time, an NTP exchange, a pulse per second);
  steps and frequencies for the system clock come out, from an
  `anyway-ptp-servo` servo (Kalman by default, PI as the control). No
  I/O, so tests feed it synthetic readings. `SysConfig::ntp` sets it for
  NTP's polls.
- `utc_offset`: TAI − UTC, where it came from, and the leap-second table
  (the IETF/NIST `leap-seconds.list` format).
- `linux::SystemClock` (Linux only): `CLOCK_REALTIME` steered through
  `clock_adjtime`, taken over from the kernel's own discipline, a leap
  second armed in the kernel.
- `Oscillator`: the models the Kalman servo is given (a measured crystal,
  typical TCXO and OCXO figures, or your own Allan deviations).

Anyway Stream's `anyway phc sys` and `anyway ptp sys` use it, and
`anyway-stream`'s `phc_tools` re-exports it under the old paths. Anyway
Clock's NTP daemon is to use it for its client side.

Licence: AGPL-3.0-or-later (see LICENSE).
