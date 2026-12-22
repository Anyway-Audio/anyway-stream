<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# anyway-ptp-servo: simulated results, PI against Kalman

Stage 4 of the Rust PTP study (aes-coordination
`notes/ptp-rust-study-2026-12-20.md`, sections 5.1, 5.3 and 5.6): both
servos on the same simulated clocks and networks. These are **simulated**
figures from model oscillators and networks, not measurements. The model
values (a crystal 15 ppm off with σ_y(1 s) 3e-10 white FM and 1e-10
random-walk FM; a TCXO with 1e-10 and 1e-11; hardware stamps of 4 ns,
software stamps of 500 ns with a 2 µs mean late tail; a switch adding
exponential delay of 50 ns mean) are chosen to be plausible and are
**UNVERIFIED** against the TimeHAT, the i226 or the Pi 5. The bench
baseline of 2026-12-22 replaces them with recorded data (see "Replaying
the bench logs" below).

How the table is made: every scenario runs for each of the seeds 1, 2 and
3 with each servo. RMS and TDEV are the root of the mean square over the
seeds, p99 the mean, and peaks, MTIE, lock and recovery times the worst
seed. Figures are of the **true** time error (follower minus leader),
which the simulator knows, sampled at every Sync interval after the
warm-up. A run gives the same bits on every system: the crate's own
`ln`, `exp` and `sqrt` and a seeded xoshiro256** are used, and CI checks
this table against the code (`tests/scenarios.rs`), so it cannot go stale.

- PI: `PiServo` with ptp4l's defaults (kp 0.7, ki 0.3 for hardware stamps
  and 0.1, 0.001 for software, scaled by the sync interval as ptp4l's
  `pi_*_exponent` and `pi_*_norm_max` options say; first step at 20 µs;
  no later steps), behind ptp4l's default delay filter (moving median of
  10).
- Kalman: `KalmanServo` with its defaults, told the oscillator's stated
  Allan deviation (except in `hw-xo-lan-told-tcxo`), behind the same
  delay filter.
- Both get the same samples, the same step policy and a 500 ppm frequency
  limit. "lock" is the time from start until the error stays under the
  bound for 60 s; "recovery" the same from a leader or path step or from
  the end of an outage. Δf RMS is the change of the frequency set per
  Sync interval: what a follower's audio clock sees.

<!-- BEGIN GENERATED: cargo run -p anyway-ptp-servo --release -- sim --write -->

| Scenario | Servo | RMS ns | p99 ns | max ns | MTIE 1/10/100 s ns | TDEV 1/10/100 s ns | lock 1 µs / 100 ns s | recovery 1 µs / 100 ns s | holdover error (1σ predicted) ns | Δf RMS ppb |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `hw-tcxo-lan` | PI | 19.3 | 56.9 | 114 | 132 / 151 / 157 | 11.4 / 5.02 / 1.50 | 0.2 / 3.5 | – | – | 105 |
| `hw-tcxo-lan` | Kalman | 4.41 | 10.5 | 13.6 | 2.60 / 7.89 / 17.1 | 0.24 / 0.84 / 2.20 | 0.2 / 1.8 | – | – | 0.55 |
| `hw-xo-lan` | PI | 19.3 | 57.0 | 114 | 132 / 150 / 158 | 11.4 / 5.02 / 1.50 | 0.2 / 3.5 | – | – | 105 |
| `hw-xo-lan` | Kalman | 6.46 | 16.2 | 21.2 | 8.27 / 25.1 / 32.7 | 0.76 / 2.96 / 2.20 | 0.2 / 1.8 | – | – | 1.78 |
| `hw-xo-lan-told-tcxo` | PI | 19.3 | 57.0 | 114 | 132 / 150 / 158 | 11.4 / 5.02 / 1.50 | 0.2 / 3.5 | – | – | 105 |
| `hw-xo-lan-told-tcxo` | Kalman | 14.3 | 36.3 | 79.2 | 102 / 103 / 103 | 1.11 / 2.88 / 9.78 | 0.2 / 1.8 | – | – | 4.42 |
| `hw-xo-loaded` | PI | 4175 | 19746 | 61753 | 60118 / 73294 / 73294 | 2303 / 1237 / 337 | 3598.8 / never | – | – | 22350 |
| `hw-xo-loaded` | Kalman | 136 | 317 | 376 | 60.5 / 167 / 429 | 4.61 / 16.8 / 63.8 | 10.1 / 1176.4 | – | – | 11.1 |
| `sw-xo-lan` | PI | 315 | 747 | 1205 | 777 / 1181 / 1598 | 58.5 / 113 / 60.7 | 225.4 / never | – | – | 561 |
| `sw-xo-lan` | Kalman | 168 | 356 | 419 | 53.5 / 178 / 444 | 4.72 / 16.7 / 57.0 | 17.4 / 1260.9 | – | – | 11.4 |
| `hw-xo-temp` | PI | 19.2 | 56.8 | 114 | 132 / 150 / 158 | 11.4 / 5.02 / 1.53 | 0.2 / 3.5 | – | – | 105 |
| `hw-xo-temp` | Kalman | 10.2 | 39.7 | 115 | 106 / 106 / 138 | 1.48 / 3.55 / 4.41 | 0.2 / 1.8 | – | – | 4.94 |
| `hw-xo-loss` | PI | 23.8 | 73.9 | 213 | 226 / 294 / 294 | 14.2 / 6.42 / 1.93 | 0.6 / 32.0 | – | – | 96.7 |
| `hw-xo-loss` | Kalman | 7.58 | 19.4 | 33.8 | 9.78 / 30.0 / 47.2 | 0.86 / 3.18 / 2.80 | 0.6 / 1.1 | – | – | 1.94 |
| `hw-xo-delay-step` | PI | 99.1 | 58.8 | 6513 | 6514 / 7157 / 7157 | 57.7 / 33.1 / 10.4 | 0.2 / 3.5 | 2.0 / 5.8 | – | 155 |
| `hw-xo-delay-step` | Kalman | 6.46 | 16.2 | 21.2 | 8.27 / 25.1 / 32.7 | 0.76 / 2.96 / 2.20 | 0.2 / 1.8 | 0.0 / 0.0 | – | 1.78 |
| `hw-xo-leader-step` | PI | 1126 | 60.3 | 100009 | 100333 / 124272 / 124272 | 734 / 194 / 20.3 | 0.2 / 3.5 | 7.0 / 8.6 | – | 922 |
| `hw-xo-leader-step` | Kalman | 1942 | 18.4 | 99999 | 100002 / 100055 / 100055 | 1090 / 767 / 265 | 0.2 / 1.8 | 3.1 / 4.6 | – | 1316 |
| `hw-xo-asym` | PI | 207 | 257 | 314 | 132 / 150 / 158 | 11.4 / 5.02 / 1.50 | 1.6 / never | – | – | 105 |
| `hw-xo-asym` | Kalman | 203 | 216 | 221 | 8.27 / 25.1 / 32.7 | 0.76 / 2.96 / 2.20 | 0.2 / never | – | – | 1.78 |
| `hw-tcxo-holdover` | PI | 58674 | 110994 | 224059 | 224805 / 278387 / 278387 | 856 / 3257 / 10282 | 0.2 / 3.5 | 7.8 / 11.4 | 224059, 58904, 56227 | 1263 |
| `hw-tcxo-holdover` | Kalman | 370 | 847 | 1220 | 1092 / 1212 / 1219 | 5.25 / 21.2 / 71.1 | 0.2 / 1.8 | 0.1 / 12.6 | 138 (837), 1097 (831), 1220 (966) | 12.5 |
| `pps-tcxo` | PI | 10.6 | 27.1 | 41.9 | 48.9 / 67.9 / 79.1 | 8.27 / 3.72 / 0.96 | 2.0 / 2.0 | – | – | 20.3 |
| `pps-tcxo` | Kalman | 2.55 | 7.16 | 8.98 | 1.05 / 6.61 / 13.4 | 0.09 / 0.75 / 1.33 | 2.0 / 2.0 | – | – | 0.17 |

- `hw-tcxo-lan`: TCXO, hardware stamps, one lightly loaded switch; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-lan`: crystal, hardware stamps, one lightly loaded switch; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-lan-told-tcxo`: as hw-xo-lan, but the Kalman servo is told the oscillator is the TCXO (a wrong datasheet); 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-loaded`: crystal, hardware stamps, loaded switch without PTP support (PDV 2 µs mean, bursts), 1 % loss; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `sw-xo-lan`: crystal, software stamps, one lightly loaded switch; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-temp`: crystal, hardware stamps, +500 ppb temperature step (τ 120 s) at 1200 s; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-loss`: crystal, hardware stamps, 20 % of Syncs and Delay_Reqs lost; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-delay-step`: crystal, hardware stamps, path delay +10 µs both ways at 1200 s; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-leader-step`: crystal, hardware stamps, leader time +100 µs at 1200 s (no later steps, as ptp4l's default); 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-xo-asym`: crystal, hardware stamps, 400 ns asymmetry (both servos see −200 ns they cannot remove); 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `hw-tcxo-holdover`: TCXO, hardware stamps, no packets for 30 min from 1200 s; 3600 s at 0.125 s intervals, warm-up 300 s, start 150 µs off.
- `pps-tcxo`: ts2phc's case: a 1 PPS on the steered clock, 10 ns jitter, TCXO; 3600 s at 1 s intervals, warm-up 300 s, start 150 µs off.

<!-- END GENERATED -->

## What the table says

- **Offset.** The Kalman servo's RMS time error is 3.0 to 4.4 times
  smaller than PI's with hardware stamps on a quiet LAN (4.41 against
  19.3 ns with a TCXO, 6.46 against 19.3 ns with a crystal), and 4.1
  times smaller on a 1 PPS (2.55 against 10.6 ns, ts2phc's case). Its
  peaks are 5 to 8 times smaller.
- **Bad networks.** Behind a loaded switch without PTP support (PDV of 2
  µs mean with 50 µs bursts), PI is thrown tens of µs by each burst (RMS
  4.2 µs, peak 62 µs); the Kalman servo's gate keeps it at 136 ns RMS,
  376 ns peak. With 20 % of packets lost: 7.6 against 23.8 ns. A path
  delay step of 10 µs moves PI by 6.5 µs while the delay median catches
  up; the Kalman's gate holds it under its normal noise.
- **Frequency.** The Kalman servo moves the frequency about 20 to 2000 times
  less per Sync interval (0.55 against 105 ppb with a TCXO), except around
  a leader step, where it slews harder than PI (1316 against 922 ppb RMS
  over the hour).
- **Holdover.** After 30 minutes without packets (TCXO), PI, which keeps
  the last frequency it set as ptp4l does, is off by 56 to 224 µs; the
  Kalman servo, which holds its estimate of the leader's rate, by 0.14 to
  1.2 µs. Its predicted one-sigma error (0.83 to 0.97 µs) covers the real
  error to within 1.4 σ in each run; PI predicts nothing. That prediction
  is what truthful clockAccuracy (study 5.1 f) is built from.
- **Lock.** Both step on the second sample (within 1 µs at once). PI
  takes 3.5 s to stay within 100 ns, the Kalman servo 1.8 s; after a
  100 µs leader step the Kalman servo is back within 1 µs in 3.1 s and
  100 ns in 4.6 s (PI: 7.0 and 8.6 s, overshooting by about 24 µs).
- **What neither can see.** A 400 ns path asymmetry biases both by
  −200 ns (IEEE 1588-2019 11.3 assumes a symmetric path); only a
  measured `delayAsymmetry` correction removes it.

## Where PI does better

Listed in `tests/scenarios.rs` as the exceptions to "the Kalman servo is
at least as good"; that test fails if one stops being true, so this list
stays current. Figures are compared within 2 % and 1 ns.

- **A leader step: RMS and TDEV.** The Kalman servo does not believe a
  100 µs step until its CUSUM has seen eight far-off samples (1 s at 8
  per second); PI follows the first sample. That second of full error
  dominates the hour's RMS (1942 against 1126 ns). The same wait is what
  keeps a 10 µs path step, or a burst of delayed packets, from moving the
  clock at all. Recovery to 1 µs and 100 ns is still faster than PI's.
- **TDEV at 100 s.** PI's high gain follows slow wander more tightly. The
  margin is under 1 ns where the Kalman is told the right oscillator
  (2.20 against 1.50 ns on a LAN, 1.33 against 0.96 ns on a PPS), but
  larger during a temperature step (4.41 against 1.53 ns) and when told
  a TCXO's stability while running on a crystal (9.78 against 1.50 ns):
  the stated Allan deviation should be the datasheet's, not better.

## Replaying the bench logs (Tuesday 2026-12-22)

`anyway-servo replay` reads ptp4l, ts2phc and phc2sys output and runs both
servos on it. It takes linuxptp's own steering out of the recorded offsets
(each `freq` it set, held to the next sample, and each step), which leaves
the clock as if unsteered, then closes the loop again with each servo.
This is exact for noise that does not depend on the steering (oscillator,
stamps, network); the logs' rounding (1 ns, 1 ppb, 1 ms) adds a little. A
replay of a simulated PI run printed as ptp4l prints it gives back its
recorded offsets (`tests/replay.rs`).

Record so that every sample is printed:

- ptp4l: `summary_interval` equal to `logSyncInterval` (for 8 Syncs a
  second, `summary_interval -3`); otherwise ptp4l prints only `rms`
  summaries, which the replay counts and cannot use. `-m` (stdout) or the
  journal both work; keep the monotonic time in the brackets.
- ts2phc: its per-pulse `offset ... s2 freq ...` lines, as printed by
  default.
- If the time allows, also a run with `free_running 1` on the follower:
  pure open-loop data, nothing to take out.

Then, with the binary built (`cargo build -p anyway-ptp-servo --release`):

```text
anyway-servo replay ptp4l.log --source hw
anyway-servo replay ts2phc.log --source pps --label /dev/ptp0
anyway-servo replay ptp4l-free.log --free-running --source hw
```

Options: `--interval S` (otherwise the median spacing, rounded to a power
of two), `--warmup S` (60), `--smooth S` (16), `--no-snap` (keep the
millisecond times instead of the Sync grid). It prints:

1. **PI against linuxptp's own outputs** (`echo_pi`): the recorded offsets
   fed to `PiServo` open loop, and the largest and RMS difference from the
   `freq` linuxptp printed. This is the gate "PI matches linuxptp within
   noise" (study 5.6, stage 4). On a simulated log it is 0.72 ppb at most
   (the first frequency estimate, from millisecond times). The gate is
   unproven until it is run on real logs with linuxptp's servo closing
   the loop (the bench, 2026-12-22): the simulated log is our own PI's
   output, and the one real log in the tests is free-running.
2. **Error against a stand-in for the truth**: a bench has no second
   reference, so the error is taken against a straight line fitted over
   16 s on either side of each sample of the unsteered clock. No causal
   servo can beat a fit that also sees the future; wander faster than the
   window counts as noise. On a simulated log it gives 18.1 ns for the
   recorded PI run where the simulator's truth says 19.3 ns.
3. **Measured offsets**, noise included. A servo that follows every
   sample shows small measured offsets and a large true error, so this
   row favours PI; it is printed so that it can be compared with
   linuxptp's own output.

`tests/data/ptp4l-4.4-free-running-sw.log` is real ptp4l 4.4 output (a
follower with `free_running 1` and software stamps, over a veth pair
between two network namespaces of one host), read in CI.

## The system clock: a Raspberry Pi 5, recorded and modelled (2026-12-22)

`anyway phc sys` against phc2sys on a Pi 5 (aes-coordination
`notes/phc-cmp*`, 2026-12-21: `PTP_SYS_OFFSET_EXTENDED`, 5 brackets,
1 Hz, 600 s a run, two A-B-A sets) gave 17/66 ns median/p99 against
phc2sys's 17/60. Why, and what can do better:

- **The 6 ns is noise.** 540 samples after settling put the p99 at the
  sixth largest; bootstrap 95 % intervals are 55 to 71 ns (ours) and
  54 to 64 (phc2sys). The errors are Gaussian (p99 2.3 to 2.6 times the
  RMS) and no reading was late (24 of 3600 judge brackets off the
  1037 / 1055 / 1056 ns modes, all in the first seconds): no outliers to
  filter, nothing for SCHED_FIFO to remove at this load.
- **What sets the RMS:** white reading noise of 18 ns (the unsteered
  clock's TDEV is 18 / 12.6 / 10.5 ns at 1 / 2 / 4 s in all four of our
  runs) against random-walk FM of about 1.75 × 10⁻⁹ at 1 s (TDEV rising
  as τ^1.5 from 8 s). `bench::ClockModel::PI5_SYSTEM_CLOCK` is that
  model; PI on it has an RMS of 19.6 ns, on the recorded phc2sys run 20.5.
- **The tail we did have:** the Kalman servo with one fixed model. In the
  two runs taken while the board warmed, its p99 against the 16 s
  stand-in for the truth was 130 and 160 ns where PI's was 92 and 59: the
  clock wandered faster than the model. That is what `AdaptiveServo`
  fixes, and it is `anyway phc sys`'s default from 2026-12-22.

### Replayed on the six recorded runs

`anyway-servo replay LOG --oscillator 1e-9,3e-9` (Kalman with the
crystal model of `anyway phc sys`). Each cell: RMS / p99 ns of the error
against a two-sided line fit to the unsteered clock (the stand-in for
the truth) over 16 s, after 60 s. Run 1 is the first set (the old Kalman
model, the board warming), run 2 the second.

| Run | recorded | PI | Kalman, crystal | adaptive |
|---|---|---|---|---|
| 1, ours, A1 | 269 / 662 | 26.9 / 91.5 | 37.1 / 129.8 | 29.1 / 82.6 |
| 1, phc2sys, B | 23.9 / 53.4 | 23.9 / 53.9 | 25.2 / 51.7 | 22.9 / 53.0 |
| 1, ours, A2 | 105 / 316 | 25.8 / 59.4 | 32.4 / 159.5 | 24.5 / 56.0 |
| 2, ours, A1 | 23.4 / 57.5 | 22.8 / 53.8 | 23.4 / 57.5 | 22.2 / 51.8 |
| 2, phc2sys, B | 20.5 / 47.6 | 20.5 / 47.5 | 16.5 / 44.1 | 16.5 / 42.5 |
| 2, ours, A2 | 20.2 / 55.6 | 21.7 / 49.2 | 20.2 / 55.6 | 19.2 / 48.0 |

The adaptive servo's p99 is at or under PI's in all six, and its RMS in
five (run 1 A1, the first minutes of a warming board, is 29.1 against
26.9). Against an 8 s stand-in its p99 is under PI's in five of six (run
1 A1: 60.1 against 51.1). The replay is checked against itself: our own
run 2 A1 replayed through the servo that recorded it gives back its
recorded figures (23.4 ns RMS); and PI replayed on phc2sys's run gives
back phc2sys's (20.5). Three of the logs are in `tests/data`, and
`tests/replay.rs` holds the adaptive servo's RMS at or under PI's and its
p99 within 5 % (the p99 of a 540-sample run is one event: in run 1 A2 the
five largest errors of both servos are one disturbance of the clock).

### Modelled: read rate and reading noise

`anyway-servo bench` (8 seeds × 3600 s, after 120 s; true error):

| Servo | reads/s | median | p99 | p99.9 | max | RMS | settle to 100 ns, s |
|---|---:|---:|---:|---:|---:|---:|---:|
| PI (phc2sys's defaults) | 1 | 13.2 | 50.5 | 64.6 | 80.6 | 19.6 | 2.0 |
| Kalman, crystal (before) | 1 | 11.7 | 44.8 | 59.4 | 73.2 | 17.3 | 2.0 |
| Kalman told the true model (a bound) | 1 | 10.8 | 41.7 | 54.5 | 71.2 | 16.1 | 2.0 |
| adaptive | 1 | 11.1 | 43.1 | 56.1 | 78.8 | 16.5 | 2.0 |
| PI | 8 | 4.8 | 18.4 | 23.5 | 35.0 | 7.1 | 1.8 |
| adaptive | 8 | 4.4 | 17.0 | 21.9 | 31.4 | 6.6 | 0.2 |
| adaptive, reading noise 8 ns (the mean of 5, if independent) | 8 | 2.5 | 9.4 | 12.1 | 18.0 | 3.7 | 0.2 |

- At 1 Hz the adaptive servo is within 4 % of the bound and 15 % under
  PI's p99. There is little more to win at 1 Hz on this clock: the
  reading noise and the wander leave no servo much room.
- Reading 8 times a second takes the p99 from 43 to 17 ns; the mean of
  a reading's brackets, if their errors are independent, halves it
  again. Both assume the reading noise stays white and independent at
  those rates (**UNVERIFIED**): `scripts/phc-read-noise.py` measures it
  (docs/phc-perf-protocol.md, step 1).
- PI above 1 Hz here scales its gains with the interval as ptp4l(8)
  documents (`pi_proportional_exponent` −0.3 and so on); phc2sys(8)
  documents `-P` and `-I` as constants, so `phc2sys -R 8` may differ
  from this row: the protocol's `l8` run measures it.

## How it plugs into Stream

The servo is sans-IO and has no knowledge of ports. The follower (or a
future ts2phc) owns a `Box<dyn Servo>` and, per Sync with a known delay:

1. builds a `Sample` (local receive time t2, offset, delay, and
   `StampSource::Hardware` or `Software` from the stamp actually used;
   or an `Exchange` through `DelayFilter` for ptp4l's moving median);
2. calls `Servo::sample` and applies the `Decision`: on `Jump` step the
   clock by `step_ns`, then set `freq_ppb` (to `clock_adjtime` on the PHC);
3. when Syncs stop, calls `enter_holdover()` once, sets the frequency it
   returns, and announces from
   `uncertainty(elapsed)`; on a new leader, `reset()`.

A follower that maps time and steers nothing (Stream on a laptop today)
uses `estimate()` instead of applying decisions; that mode needs a
servo-side flag to stop assuming its decisions are applied, which is
left for when the hardware-timestamping work lands.
