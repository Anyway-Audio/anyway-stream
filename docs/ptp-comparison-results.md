<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# Our PTP clock against the others: results

Mode (a) of [ptp-comparison-protocol.md](ptp-comparison-protocol.md), run on
2026-12-22: simulated clocks, real packets in network namespaces, software
timestamps, 205 runs, none missing, our clock from commit 8d7569c1. **It
ranks programs under equal
conditions; it does not say how accurate any of them is on a real
network**, and says nothing of hardware timestamps. Mode (b), on two
Raspberry Pis, has not been run.

## The answer

Error of each follower's clock, median / 99th percentile, the median of
five rounds:

| scenario | **ours** | ours on main | ptp4l | ptp4l, linreg | statime | ptpd | PPSi |
|---|---|---|---|---|---|---|---|
| quiet, 1 Sync a second | 2.77 µs / 8.84 µs | 17.61 µs / 20.72 µs | 3.26 µs / 5.97 µs | 5.18 µs / 6.80 µs | 5.01 µs / 6.12 µs | 111.09 µs / 536.08 µs | 13.65 µs / 58.17 µs |
| quiet, 8 a second | 2.01 µs / 5.24 µs | 21.89 µs / 25.91 µs | 2.21 µs / 6.10 µs | 4.27 µs / 10.94 µs | 4.64 µs / 7.13 µs | 202.04 µs / 1.02 ms | 14.77 µs / 54.88 µs |
| 100 µs of jitter | 8.62 µs / 14.02 µs | 25.22 µs / 59.74 µs | 15.68 µs / 39.71 µs | 18.16 µs / 74.33 µs | 5.14 µs / 10.95 µs | 343.07 µs / 1.34 ms | 35.95 µs / 105.82 µs |
| 10 % loss | 6.88 µs / 13.15 µs | 16.69 µs / 21.25 µs | 5.45 µs / 9.05 µs | 5.75 µs / 13.63 µs | 4.18 µs / 10.78 µs | 59.71 µs / 167.47 µs | 34.19 µs / 53.80 µs |
| 200 µs asymmetry | 3.27 µs / 8.91 µs | 11.41 µs / 112.23 µs | 5.21 µs / 17.06 µs | 10.91 µs / 28.99 µs | 4.85 µs / 10.43 µs | 97.99 µs / 519.15 µs | 15.13 µs / 65.12 µs |
| loaded 100 Mbit/s links | 9.54 µs / 21.66 µs | 186.13 µs / 233.71 µs | 192.92 µs / 492.20 µs | 245.99 µs / 748.68 µs | 163.53 µs / 3.01 ms | 212.46 µs / 1.38 ms | 111.29 µs / 522.44 µs |

By the pass rule (losses counted on median, p99, p99.9, times to lock, and
the events):

| against | anyway | wins | ties | losses | lost |
|---|---|---|---|---|---|
| anyway-main | **falls short** | 26 | 10 | 1 | loss-8 lock 100 µs |
| anyway-swnoise2 | **falls short** | 6 | 23 | 8 | quiet-1 median, pdv-8 median, pdv-8 p99, pdv-8 p99.9, loss-8 median, load-8 median, load-8 p99, load-8 p99.9 |
| ppsi | **falls short** | 35 | 1 | 1 | loss-8 lock 100 µs |
| ptp4l | **falls short** | 28 | 5 | 4 | quiet-1 p99, quiet-1 p99.9, loss-8 p99, events link: back |
| ptp4l-linreg | **falls short** | 20 | 11 | 6 | quiet-1 p99, quiet-1 p99.9, quiet-1 lock 100 µs, quiet-1 lock 20 µs, quiet-8 lock 20 µs, events step |
| ptp4l-twin | **falls short** | 29 | 7 | 1 | events link: back |
| ptpd | **exceeds** | 37 | 0 | 0 | - |
| statime | **falls short** | 10 | 20 | 7 | quiet-8 lock 20 µs, pdv-8 median, loss-8 lock 100 µs, asym-8 lock 20 µs, events step, events link: worst, events holdover 300 s |

`anyway-main` is our clock before this work, `anyway-swnoise2` an
experiment (below), `ptp4l-twin` a second ptp4l set up as the first.

In words:

* **ptpd: we exceed it.** PPSi: 35 wins, 1 tie, 1 loss (its time to 100 µs
  under loss, 9 s against our 13), so by the letter we fall short of it.
* **ptp4l: we fall short by the rule**, with 28 wins, 5 ties and 4 losses.
  Three of the four (p99 or p99.9 on the quiet network at 1 Sync a second,
  p99 under loss) are in the two scenarios where the rule also calls the
  two identical ptp4l's different, so they weigh nothing. The fourth is
  real: when a lost link returns, ptp4l stays within 20 µs and ours leaves
  it for about 14 s.
* **ptp4l with `linreg`: we fall short**, on p99 at 1 Sync a second, the
  time to 20 µs, and the time to follow a step.
* **statime: we fall short**, with 10 wins, 20 ties and 7 losses. It is the
  closest to us: it wins on the median under jitter, on getting to 20 µs,
  on steps, and on five minutes of holdover (10 µs against 32); we win on
  the quiet network at 8 Syncs a second and by 10 to 20 times on the
  loaded one.
* **As leader: a tie** with all four, by how well ptp4l and statime follow
  each (1 loss and 2 wins of 16 comparisons).
* **Interoperability: we work with every program**, as leader and as
  follower, E2E and P2P, at both rates: 20 combinations with ours leading
  ptp4l (both servos), ptpd, statime and PPSi, and 16 with ours following. Elections: in all 14 only the better clock announced, and the
  other took over in 2.3 to 10.6 s; ours takes 5.9 to 10.6 s, ptp4l 5.8 to
  6.9.
* **Hostile messages: ours was not moved by any** of the malformed ones.

## What was wrong with ours, and is fixed

On `main` (2026-12-22) our follower was 11 to 23 µs off on a quiet
network and about 185 µs on a loaded one, and ptp4l and statime were 31 to
44 µs off our leader, where they were within 6 µs of ptp4l. Three faults:

1. **Average Syncs with the least delay.** The time was a line through all
   the Syncs plus the *smallest* path delay: early by half of the average
   queueing, however long one waits. It is now taken from the fastest
   quarter of the packets both ways (`follower.rs`, `fastest`).
2. **Departures stamped by the program** around the send call, which on a
   busy machine ends late. They are stamped by the kernel now: pull
   request #164, merged into this one. The first campaign (below) used an
   equal change of this branch's own, since dropped for #164's.
3. **Path delays from the first seconds stayed wrong** for as long as they
   were kept: each was measured against the line through the Syncs of its
   moment, and the first lines are poor. They are worked out again as the
   line is redrawn.

## Where we still lose, and why

* **The 20 to 30 s after every lock**: at the start, when a link returns,
  when a leader does. It is mostly the system clock's servo
  (`anyway-ptp-servo` through `phc_tools`), which does not keep the
  frequency it knew. In events.r1 the clock was 2 to 3 µs off through 30 s
  without a link, at -15.0 ppm. The link came back; the first readings were
  about 5 µs out, as a new line through few Syncs is; the servo went to
  -17.4 and then -19.6 ppm, stayed below -17 for 10 s, and had driven the
  clock to -24 µs by the time it turned. A servo that held on to -15 ppm
  with the confidence 30 s of holdover had earned would have stayed.
  *For the owners of the servo and `phc_tools`.*
  *Tried:* `phc_tools/sys.rs` tells the Kalman servo that its readings
  carry a card's noise (`StampSource::Hardware`, 20 ns) whatever the stamps
  are. With `Software` (5 µs), which is `anyway-swnoise2`, these seconds
  are no better, so that is not the cause; but in the steady state it is
  better under jitter and load (8 measures better, 6 worse, 23 tied).
* **A step of the leader's time** (3 s): about 8 s, where statime steps
  at the next Sync and `linreg` within 1 s. Ours waits for
  three Syncs in a row to agree, measures the path afresh, and the servo
  passes over a reading after its own step. The first of these is
  deliberate: a program that steps at one Sync can be stepped by one
  forged or broken Sync. ptp4l's PI servo took 37 s; ptpd and PPSi were not back
  within 100 µs before the next event.
* **CPU.** 6 ms a second (0.6 % of one core here) against 0.3 to 1.3 for
  the others: the service's timer wakes every 2 ms (`POLL_INTERVAL`,
  `ptp_service.rs`). It matters on a small device. Memory is 7 MiB,
  as statime's.
* **5000 followers** asking once a second: we answer about 1130 a second,
  by design (a bound shared by all requesters, against floods); the others
  answered all. Every one of 1000 is answered.

## The other programs

* **ptp4l goes out of service for 16 s at a malformed message**
  (`FAULT_DETECTED`, its default `fault_reset_interval`), as leader and as
  follower. While it leads, one bad packet every 16 s stops everybody's
  time. Ours, statime, ptpd and PPSi go on.
* **ptpd and PPSi took their time from mutated or corpus messages**: ptpd's
  clock went decades off, PPSi's hours. Ours, with our
  own clock leading, stayed within 7 µs, as before them.
* **PPSi's follower and ptpd's** hold to tens and hundreds of microseconds
  under quiet conditions; ptpd's error swings slowly for minutes.
* **ptp4l under a PPSi leader** did not start steering in its first 60 s.
  Ours followed it.

## What the comparison cannot settle

* Differences under a few microseconds on the quiet network. Each cable
  and node here has a bias of its own of up to about 8 µs from run to run
  (the signed means), which rounds and the shuffled order spread but do
  not remove. Where the two ptp4l twins were "called different", a verdict
  against ptp4l in the same scenario has the same weight, that is none.
* ptpd and PPSi slew their start at 500 ppm at most, so in 120 s of
  settling they were not always done; their steady figures carry that.

## Runs not in the tables

Nothing is left out unsaid. Before this campaign, on the same day:

* A single round on `main` alone (12 runs), which showed faults 1 and 2.
* A first campaign of 165 runs, none missing, with faults 1 and 2 fixed
  and not 3 (commit e12e2129). Its verdicts:

| against | anyway | wins | ties | losses | lost |
|---|---|---|---|---|---|
| anyway-main | **exceeds** | 29 | 8 | 0 | - |
| ppsi | **falls short** | 33 | 2 | 2 | quiet-1 lock 100 µs, loss-8 lock 100 µs |
| ptp4l | **falls short** | 27 | 5 | 5 | quiet-1 p99, quiet-1 p99.9, loss-8 median, loss-8 p99, loss-8 p99.9 |
| ptp4l-linreg | **falls short** | 21 | 10 | 6 | quiet-1 p99, quiet-1 p99.9, quiet-1 lock 100 µs, quiet-1 lock 20 µs, quiet-8 lock 20 µs, events step |
| ptp4l-twin | **falls short** | 29 | 6 | 2 | quiet-1 p99, quiet-1 p99.9 |
| ptpd | **exceeds** | 37 | 0 | 0 | - |
| statime | **falls short** | 8 | 20 | 9 | quiet-1 lock 100 µs, quiet-8 lock 100 µs, quiet-8 lock 20 µs, pdv-8 lock 20 µs, loss-8 median, loss-8 p99, loss-8 p99.9, events step, events link: worst |

* 18 interoperability and election runs of that campaign's first round
  were made again with a nearer start and a longer watch (the protocol
  says why); its one hostile run had ptp4l leading, which went out of
  service; its crowd came from one address, which our leader bounds to
  256 answers a second (25.8 % of 1000 were answered).
* An experiment with the servo's noise figure and a check of the merge
  with #164, 3 rounds each, stopped half way for the final campaign.

The raw logs (judge, every program's own, captures) are on the machine that
ran this, not in the repository.

## The report

As `scripts/ptp-compare/report.py` wrote it.

### Steady scenarios

Each figure is the median over the rounds.

#### quiet-1

5 rounds of 300 s; leader ptp4l; this machine's load average 14 to 56.

| follower | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs | signed mean | crashed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 2.77 µs | 8.84 µs | 9.16 µs | 9.17 µs | 4.03 µs | 0.05 µs | 1.21 µs | 0.64 µs | 19.1 s | 20.2 s | 1.92 µs | - |
| anyway-main | 17.61 µs | 20.72 µs | 20.82 µs | 20.82 µs | 17.50 µs | 0.04 µs | 1.21 µs | 1.14 µs | 18.2 s | 80.0 s | -17.40 µs | - |
| anyway-swnoise2 | 2.59 µs | 9.02 µs | 9.34 µs | 9.35 µs | 3.83 µs | 0.06 µs | 1.28 µs | 1.12 µs | 18.2 s | 32.0 s | 1.37 µs | - |
| ppsi | 13.65 µs | 58.17 µs | 60.17 µs | 60.28 µs | 20.16 µs | 0.16 µs | 0.62 µs | 2.41 µs | 60.9 s | 225.2 s | 15.32 µs | - |
| ptp4l | 3.26 µs | 5.97 µs | 6.56 µs | 6.65 µs | 3.34 µs | 0.16 µs | 0.57 µs | 0.29 µs | 28.8 s | 28.8 s | 3.23 µs | - |
| ptp4l-linreg | 5.18 µs | 6.80 µs | 6.96 µs | 6.98 µs | 5.31 µs | 0.04 µs | 0.45 µs | 0.56 µs | 15.6 s | 16.9 s | 5.23 µs | - |
| ptp4l-twin | 5.55 µs | 8.30 µs | 9.22 µs | 9.29 µs | 5.56 µs | 0.18 µs | 0.59 µs | 0.57 µs | 28.8 s | 28.8 s | 5.49 µs | - |
| ptpd | 111.09 µs | 536.08 µs | 551.74 µs | 552.88 µs | 215.59 µs | 0.09 µs | 0.89 µs | 25.36 µs | 277.8 s | never | 87.30 µs | - |
| statime | 5.01 µs | 6.12 µs | 6.16 µs | 6.16 µs | 5.06 µs | 0.04 µs | 0.25 µs | 0.33 µs | 17.2 s | 22.0 s | 5.04 µs | - |

**quiet-1: anyway against each** (median ratio of ours to theirs)

| against | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs |
|---|---|---|---|---|---|---|---|---|---|---|
| anyway-main | win 0.21 | win 0.36 | win 0.36 | win 0.36 | win 0.28 | tie 0.65 | tie 0.57 | win 0.70 | tie 1.00 | tie 0.23 |
| anyway-swnoise2 | LOSS 1.35 | tie 0.98 | tie 0.93 | tie 0.92 | tie 1.13 | tie 0.65 | tie 0.71 | tie 0.74 | tie 1.00 | tie 1.00 |
| ppsi | win 0.26 | win 0.19 | win 0.19 | win 0.19 | win 0.25 | win 0.26 | LOSS 1.39 | win 0.47 | tie 0.30 | win 0.10 |
| ptp4l | tie 1.83 | LOSS 1.78 | LOSS 1.58 | LOSS 1.56 | tie 1.88 | win 0.24 | LOSS 1.64 | LOSS 4.61 | win 0.64 | tie 0.70 |
| ptp4l-linreg | tie 1.24 | LOSS 1.43 | LOSS 1.42 | LOSS 1.42 | tie 1.25 | tie 0.81 | LOSS 3.19 | tie 1.06 | LOSS 1.17 | LOSS 1.36 |
| ptp4l-twin | tie 0.48 | tie 1.17 | tie 1.14 | tie 1.14 | tie 0.72 | win 0.25 | LOSS 1.74 | tie 1.65 | win 0.64 | tie 0.70 |
| ptpd | win 0.03 | win 0.02 | win 0.02 | win 0.02 | win 0.02 | tie 0.33 | tie 1.02 | win 0.05 | win 0.07 | win 0.00 |
| statime | tie 0.58 | tie 1.21 | tie 1.22 | tie 1.22 | tie 0.83 | tie 1.11 | LOSS 4.09 | LOSS 1.79 | tie 1.11 | tie 0.99 |

The twins (ptp4l against itself): median 0.59 **called different**, p99 0.69 **called different**, p99.9 0.71 **called different**, max 0.72 **called different**, rms 0.60 **called different**, tdev1 1.10, tdev8 1.06, tdev64 0.53 **called different**.

CPU and memory:

| follower | CPU ms a second | resident MiB |
|---|---|---|
| anyway | 5.93 | 6.77 |
| anyway-main | 5.85 | 6.86 |
| anyway-swnoise2 | 5.78 | 6.85 |
| ppsi | 0.33 | 2.82 |
| ptp4l | 0.52 | 5.76 |
| ptp4l-linreg | 0.55 | 5.78 |
| ptp4l-twin | 0.57 | 5.84 |
| ptpd | 0.43 | 3.91 |
| statime | 0.81 | 7.20 |

#### quiet-8

5 rounds of 300 s; leader ptp4l; this machine's load average 8 to 57.

| follower | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs | signed mean | crashed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 2.01 µs | 5.24 µs | 5.31 µs | 5.32 µs | 2.38 µs | 0.03 µs | 0.76 µs | 0.41 µs | 12.1 s | 29.0 s | 2.10 µs | - |
| anyway-main | 21.89 µs | 25.91 µs | 26.03 µs | 26.04 µs | 21.29 µs | 0.03 µs | 0.87 µs | 1.24 µs | 12.1 s | never | -20.91 µs | - |
| anyway-swnoise2 | 3.19 µs | 8.03 µs | 8.09 µs | 8.09 µs | 4.16 µs | 0.08 µs | 1.72 µs | 1.04 µs | 12.1 s | 26.8 s | 2.91 µs | - |
| ppsi | 14.77 µs | 54.88 µs | 57.93 µs | 58.12 µs | 24.30 µs | 0.14 µs | 0.66 µs | 2.77 µs | 67.1 s | 226.4 s | 19.71 µs | - |
| ptp4l | 2.21 µs | 6.10 µs | 6.39 µs | 6.43 µs | 2.60 µs | 0.21 µs | 0.84 µs | 0.49 µs | 49.5 s | 49.5 s | 2.20 µs | - |
| ptp4l-linreg | 4.27 µs | 10.94 µs | 13.27 µs | 15.37 µs | 5.35 µs | 1.24 µs | 1.91 µs | 0.33 µs | 12.3 s | 12.3 s | 4.33 µs | - |
| ptp4l-twin | 5.02 µs | 8.47 µs | 8.98 µs | 9.02 µs | 5.29 µs | 0.19 µs | 1.02 µs | 0.47 µs | 48.8 s | 48.8 s | 5.08 µs | - |
| ptpd | 202.04 µs | 1.02 ms | 1.05 ms | 1.05 ms | 408.32 µs | 0.09 µs | 1.30 µs | 49.29 µs | 338.5 s | never | 158.84 µs | - |
| statime | 4.64 µs | 7.13 µs | 7.22 µs | 7.22 µs | 4.54 µs | 0.03 µs | 0.35 µs | 0.69 µs | 10.3 s | 17.8 s | 4.43 µs | - |

**quiet-8: anyway against each** (median ratio of ours to theirs)

| against | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs |
|---|---|---|---|---|---|---|---|---|---|---|
| anyway-main | win 0.13 | win 0.21 | win 0.21 | win 0.21 | win 0.15 | tie 0.79 | win 0.74 | win 0.36 | tie 1.00 | tie 0.00 |
| anyway-swnoise2 | win 0.62 | win 0.67 | win 0.67 | win 0.67 | win 0.61 | tie 0.27 | win 0.44 | win 0.40 | tie 1.00 | tie 1.02 |
| ppsi | win 0.20 | win 0.10 | win 0.10 | win 0.10 | win 0.13 | win 0.19 | tie 1.15 | win 0.17 | win 0.18 | win 0.11 |
| ptp4l | win 0.69 | win 0.76 | win 0.73 | win 0.73 | win 0.77 | win 0.13 | tie 0.88 | tie 0.72 | win 0.24 | win 0.59 |
| ptp4l-linreg | win 0.41 | win 0.47 | win 0.37 | win 0.35 | win 0.43 | win 0.02 | win 0.40 | tie 1.41 | tie 0.96 | LOSS 2.38 |
| ptp4l-twin | tie 0.62 | win 0.77 | win 0.74 | win 0.74 | tie 0.63 | win 0.15 | win 0.73 | tie 1.51 | win 0.24 | win 0.59 |
| ptpd | win 0.01 | win 0.01 | win 0.01 | win 0.01 | win 0.01 | tie 0.34 | win 0.58 | win 0.01 | win 0.04 | win 0.00 |
| statime | win 0.44 | win 0.67 | win 0.67 | win 0.67 | win 0.52 | tie 0.77 | LOSS 1.44 | tie 0.99 | tie 1.10 | LOSS 1.63 |

The twins (ptp4l against itself): median 0.61, p99 0.90, p99.9 0.89, max 0.89, rms 0.69, tdev1 1.06, tdev8 0.93, tdev64 1.10.

CPU and memory:

| follower | CPU ms a second | resident MiB |
|---|---|---|
| anyway | 5.85 | 6.98 |
| anyway-main | 5.83 | 6.86 |
| anyway-swnoise2 | 6.27 | 6.84 |
| ppsi | 0.45 | 2.78 |
| ptp4l | 0.74 | 5.81 |
| ptp4l-linreg | 0.90 | 5.68 |
| ptp4l-twin | 0.79 | 5.81 |
| ptpd | 0.57 | 3.90 |
| statime | 1.26 | 7.07 |

#### pdv-8

5 rounds of 300 s; leader ptp4l; this machine's load average 8 to 45.

| follower | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs | signed mean | crashed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 8.62 µs | 14.02 µs | 14.26 µs | 14.27 µs | 9.47 µs | 0.03 µs | 0.89 µs | 1.25 µs | 11.3 s | 30.0 s | 9.15 µs | - |
| anyway-main | 25.22 µs | 59.74 µs | 60.49 µs | 60.49 µs | 30.70 µs | 0.17 µs | 4.07 µs | 3.63 µs | 32.5 s | never | -28.24 µs | - |
| anyway-swnoise2 | 4.07 µs | 12.00 µs | 12.18 µs | 12.18 µs | 5.83 µs | 0.03 µs | 0.99 µs | 2.27 µs | 12.3 s | 38.0 s | 2.94 µs | - |
| ppsi | 35.95 µs | 105.82 µs | 110.91 µs | 111.11 µs | 47.42 µs | 2.23 µs | 7.70 µs | 8.34 µs | 130.9 s | never | 37.65 µs | - |
| ptp4l | 15.68 µs | 39.71 µs | 46.67 µs | 49.78 µs | 18.30 µs | 2.96 µs | 8.26 µs | 4.97 µs | 49.4 s | never | -12.07 µs | - |
| ptp4l-linreg | 18.16 µs | 74.33 µs | 92.24 µs | 92.79 µs | 27.58 µs | 8.10 µs | 18.32 µs | 6.06 µs | 16.3 s | never | -10.84 µs | - |
| ptp4l-twin | 13.74 µs | 43.52 µs | 51.18 µs | 53.31 µs | 16.57 µs | 2.96 µs | 7.56 µs | 4.52 µs | 49.1 s | never | -12.56 µs | - |
| ptpd | 343.07 µs | 1.34 ms | 1.38 ms | 1.38 ms | 568.07 µs | 1.30 µs | 3.55 µs | 57.00 µs | never | never | -304.53 µs | - |
| statime | 5.14 µs | 10.95 µs | 11.76 µs | 11.95 µs | 6.30 µs | 0.12 µs | 0.81 µs | 2.53 µs | 16.4 s | 36.6 s | 2.03 µs | - |

**pdv-8: anyway against each** (median ratio of ours to theirs)

| against | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs |
|---|---|---|---|---|---|---|---|---|---|---|
| anyway-main | win 0.35 | win 0.21 | win 0.21 | win 0.21 | win 0.21 | win 0.17 | win 0.21 | win 0.35 | win 0.38 | win 0.00 |
| anyway-swnoise2 | LOSS 1.85 | LOSS 1.15 | LOSS 1.15 | LOSS 1.16 | LOSS 1.43 | tie 0.90 | tie 0.85 | tie 0.57 | tie 1.00 | win 0.79 |
| ppsi | win 0.16 | win 0.13 | win 0.13 | win 0.13 | win 0.16 | win 0.01 | win 0.12 | win 0.30 | win 0.09 | win 0.00 |
| ptp4l | win 0.54 | win 0.30 | win 0.27 | win 0.26 | win 0.46 | win 0.01 | win 0.11 | win 0.47 | win 0.23 | win 0.00 |
| ptp4l-linreg | win 0.47 | win 0.19 | win 0.15 | win 0.15 | win 0.34 | win 0.00 | win 0.05 | win 0.30 | tie 0.69 | win 0.00 |
| ptp4l-twin | win 0.57 | win 0.30 | win 0.27 | win 0.27 | win 0.47 | win 0.01 | win 0.18 | win 0.36 | win 0.23 | win 0.00 |
| ptpd | win 0.03 | win 0.01 | win 0.01 | win 0.01 | win 0.02 | win 0.02 | win 0.25 | win 0.03 | win 0.00 | win 0.00 |
| statime | LOSS 1.34 | tie 1.07 | tie 1.06 | tie 1.06 | LOSS 1.20 | tie 0.25 | tie 1.08 | tie 0.49 | tie 0.73 | win 0.80 |

The twins (ptp4l against itself): median 1.12, p99 1.01, p99.9 1.02, max 1.02, rms 1.01, tdev1 1.06, tdev8 1.02, tdev64 0.91.

#### loss-8

5 rounds of 300 s; leader ptp4l; this machine's load average 8 to 57.

| follower | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs | signed mean | crashed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 6.88 µs | 13.15 µs | 13.32 µs | 13.32 µs | 6.83 µs | 0.06 µs | 1.42 µs | 0.88 µs | 13.3 s | 15.2 s | 6.59 µs | - |
| anyway-main | 16.69 µs | 21.25 µs | 21.49 µs | 21.51 µs | 16.16 µs | 0.04 µs | 1.24 µs | 1.28 µs | 11.3 s | 64.2 s | -15.97 µs | - |
| anyway-swnoise2 | 2.28 µs | 12.32 µs | 12.34 µs | 12.34 µs | 4.36 µs | 0.05 µs | 1.49 µs | 1.20 µs | 13.2 s | 29.9 s | 1.55 µs | - |
| ppsi | 34.19 µs | 53.80 µs | 54.06 µs | 54.06 µs | 34.94 µs | 0.21 µs | 2.00 µs | 7.81 µs | 9.3 s | never | 33.23 µs | - |
| ptp4l | 5.45 µs | 9.05 µs | 9.36 µs | 9.43 µs | 5.57 µs | 0.23 µs | 1.07 µs | 0.87 µs | 49.8 s | 49.8 s | 5.32 µs | - |
| ptp4l-linreg | 5.75 µs | 13.63 µs | 16.94 µs | 18.21 µs | 6.26 µs | 1.51 µs | 2.33 µs | 0.78 µs | 14.1 s | 14.1 s | 5.44 µs | - |
| ptp4l-twin | 9.87 µs | 14.16 µs | 14.65 µs | 14.68 µs | 9.91 µs | 0.19 µs | 0.81 µs | 0.53 µs | 51.5 s | 51.5 s | 9.81 µs | - |
| ptpd | 59.71 µs | 167.47 µs | 170.95 µs | 171.28 µs | 80.45 µs | 0.23 µs | 2.12 µs | 18.06 µs | 198.0 s | 301.0 s | 22.19 µs | - |
| statime | 4.18 µs | 10.78 µs | 10.81 µs | 10.81 µs | 7.30 µs | 0.04 µs | 0.41 µs | 1.09 µs | 10.3 s | 17.8 s | 5.93 µs | - |

**loss-8: anyway against each** (median ratio of ours to theirs)

| against | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs |
|---|---|---|---|---|---|---|---|---|---|---|
| anyway-main | win 0.27 | win 0.44 | win 0.45 | win 0.45 | win 0.30 | tie 1.88 | LOSS 1.34 | win 0.72 | LOSS 1.18 | win 0.24 |
| anyway-swnoise2 | LOSS 1.37 | tie 1.06 | tie 0.97 | tie 0.97 | tie 1.14 | tie 1.14 | tie 1.01 | win 0.64 | tie 1.07 | tie 0.92 |
| ppsi | win 0.14 | win 0.18 | win 0.18 | win 0.18 | win 0.14 | win 0.30 | tie 0.62 | win 0.07 | LOSS 1.32 | win 0.00 |
| ptp4l | tie 1.29 | LOSS 1.16 | tie 1.06 | tie 1.05 | LOSS 1.23 | win 0.29 | tie 1.25 | tie 1.08 | win 0.27 | win 0.32 |
| ptp4l-linreg | tie 1.45 | tie 0.94 | win 0.74 | win 0.73 | tie 1.37 | win 0.03 | win 0.58 | tie 1.12 | tie 0.93 | tie 1.03 |
| ptp4l-twin | win 0.71 | tie 0.90 | tie 0.93 | tie 0.93 | win 0.69 | win 0.18 | tie 1.26 | LOSS 1.77 | win 0.28 | win 0.29 |
| ptpd | win 0.14 | win 0.08 | win 0.08 | win 0.08 | win 0.11 | win 0.36 | tie 0.88 | win 0.05 | win 0.06 | win 0.04 |
| statime | tie 1.14 | tie 0.96 | tie 0.89 | tie 0.86 | tie 0.82 | tie 0.80 | LOSS 2.55 | win 0.81 | LOSS 1.21 | tie 0.89 |

The twins (ptp4l against itself): median 0.55 **called different**, p99 0.66 **called different**, p99.9 0.67 **called different**, max 0.67 **called different**, rms 0.56 **called different**, tdev1 1.24, tdev8 1.21 **called different**, tdev64 1.04.

#### asym-8

5 rounds of 300 s; leader ptp4l; this machine's load average 8 to 56.

| follower | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs | signed mean | crashed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 3.27 µs | 8.91 µs | 9.02 µs | 9.03 µs | 4.81 µs | 0.03 µs | 0.84 µs | 1.03 µs | 11.5 s | 27.9 s | -1.44 µs | - |
| anyway-main | 11.41 µs | 112.23 µs | 114.80 µs | 114.98 µs | 40.08 µs | 0.91 µs | 9.25 µs | 13.27 µs | 12.2 s | 56.7 s | -23.13 µs | - |
| anyway-swnoise2 | 2.77 µs | 8.20 µs | 8.31 µs | 8.31 µs | 4.96 µs | 0.02 µs | 0.73 µs | 1.19 µs | 11.4 s | 28.8 s | -1.55 µs | - |
| ppsi | 15.13 µs | 65.12 µs | 65.72 µs | 65.73 µs | 28.33 µs | 0.31 µs | 1.61 µs | 3.03 µs | 85.0 s | 259.3 s | 21.65 µs | - |
| ptp4l | 5.21 µs | 17.06 µs | 18.01 µs | 18.26 µs | 6.87 µs | 0.64 µs | 1.98 µs | 0.67 µs | 48.8 s | 48.8 s | -5.58 µs | - |
| ptp4l-linreg | 10.91 µs | 28.99 µs | 39.67 µs | 42.49 µs | 13.32 µs | 3.63 µs | 4.87 µs | 1.55 µs | 12.3 s | never | -10.85 µs | - |
| ptp4l-twin | 7.53 µs | 11.40 µs | 11.64 µs | 11.67 µs | 7.85 µs | 0.37 µs | 1.40 µs | 1.34 µs | 49.0 s | 49.0 s | -2.12 µs | - |
| ptpd | 97.99 µs | 519.15 µs | 534.62 µs | 535.90 µs | 206.69 µs | 0.31 µs | 1.25 µs | 25.07 µs | 268.7 s | never | 148.75 µs | - |
| statime | 4.85 µs | 10.43 µs | 10.62 µs | 10.63 µs | 6.66 µs | 0.06 µs | 0.68 µs | 1.74 µs | 16.9 s | 19.9 s | -1.52 µs | - |

**asym-8: anyway against each** (median ratio of ours to theirs)

| against | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs |
|---|---|---|---|---|---|---|---|---|---|---|
| anyway-main | win 0.16 | win 0.08 | win 0.08 | win 0.08 | win 0.12 | win 0.03 | win 0.08 | win 0.09 | tie 1.00 | win 0.39 |
| anyway-swnoise2 | tie 1.81 | win 0.79 | win 0.79 | win 0.79 | tie 1.02 | tie 1.25 | tie 1.08 | tie 0.87 | tie 1.00 | tie 1.00 |
| ppsi | win 0.20 | win 0.10 | win 0.09 | win 0.09 | win 0.17 | win 0.12 | tie 0.71 | win 0.33 | win 0.18 | win 0.11 |
| ptp4l | win 0.50 | win 0.51 | win 0.49 | win 0.48 | win 0.52 | win 0.06 | win 0.41 | LOSS 1.24 | win 0.24 | win 0.53 |
| ptp4l-linreg | win 0.61 | win 0.27 | win 0.23 | win 0.21 | win 0.50 | win 0.01 | win 0.17 | tie 0.66 | tie 0.97 | win 0.00 |
| ptp4l-twin | win 0.65 | win 0.87 | win 0.82 | win 0.81 | win 0.67 | win 0.11 | tie 0.60 | tie 0.90 | win 0.24 | win 0.58 |
| ptpd | win 0.02 | win 0.01 | win 0.01 | win 0.01 | win 0.02 | win 0.08 | win 0.73 | win 0.04 | win 0.04 | win 0.00 |
| statime | tie 0.89 | tie 0.93 | tie 0.91 | tie 0.91 | win 0.87 | tie 0.57 | tie 1.23 | win 0.58 | win 0.68 | LOSS 1.51 |

The twins (ptp4l against itself): median 1.29, p99 1.50, p99.9 1.55, max 1.56, rms 1.32, tdev1 1.73, tdev8 1.45, tdev64 0.50.

#### load-8

5 rounds of 300 s; leader ptp4l; this machine's load average 8 to 56.

| follower | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs | signed mean | crashed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 9.54 µs | 21.66 µs | 22.04 µs | 22.05 µs | 10.75 µs | 0.08 µs | 2.30 µs | 1.61 µs | 34.3 s | 51.0 s | 9.38 µs | - |
| anyway-main | 186.13 µs | 233.71 µs | 235.66 µs | 235.93 µs | 183.47 µs | 0.21 µs | 5.74 µs | 11.98 µs | never | never | -182.21 µs | - |
| anyway-swnoise2 | 5.16 µs | 14.08 µs | 14.45 µs | 14.45 µs | 6.04 µs | 0.06 µs | 1.55 µs | 2.76 µs | 12.4 s | 42.9 s | 4.30 µs | - |
| ppsi | 111.29 µs | 522.44 µs | 602.74 µs | 619.34 µs | 196.25 µs | 26.37 µs | 84.14 µs | 61.24 µs | never | never | -132.29 µs | - |
| ptp4l | 192.92 µs | 492.20 µs | 547.57 µs | 561.01 µs | 222.42 µs | 26.80 µs | 80.00 µs | 85.62 µs | never | never | -164.86 µs | - |
| ptp4l-linreg | 245.99 µs | 748.68 µs | 856.03 µs | 900.84 µs | 324.34 µs | 83.77 µs | 196.32 µs | 79.78 µs | never | never | -168.95 µs | - |
| ptp4l-twin | 195.12 µs | 480.09 µs | 549.14 µs | 567.12 µs | 235.73 µs | 26.73 µs | 88.84 µs | 52.93 µs | never | never | -133.55 µs | - |
| ptpd | 212.46 µs | 1.38 ms | 1.40 ms | 1.40 ms | 567.34 µs | 13.69 µs | 27.49 µs | 70.69 µs | never | never | 71.66 µs | - |
| statime | 163.53 µs | 3.01 ms | 4.49 ms | 5.11 ms | 818.57 µs | 689.79 µs | 275.50 µs | 84.87 µs | never | never | -356.45 µs | - |

**load-8: anyway against each** (median ratio of ours to theirs)

| against | median | p99 | p99.9 | max | rms | tdev1 | tdev8 | tdev64 | lock 100 µs | lock 20 µs |
|---|---|---|---|---|---|---|---|---|---|---|
| anyway-main | win 0.05 | win 0.09 | win 0.09 | win 0.09 | win 0.06 | tie 0.52 | win 0.53 | win 0.12 | win 0.00 | win 0.00 |
| anyway-swnoise2 | LOSS 1.85 | LOSS 1.79 | LOSS 1.94 | LOSS 1.95 | LOSS 1.80 | tie 1.06 | tie 1.15 | win 0.59 | tie 1.00 | tie 0.94 |
| ppsi | win 0.09 | win 0.05 | win 0.04 | win 0.04 | win 0.06 | win 0.00 | win 0.02 | win 0.02 | win 0.00 | win 0.00 |
| ptp4l | win 0.05 | win 0.04 | win 0.04 | win 0.04 | win 0.05 | win 0.00 | win 0.03 | win 0.02 | win 0.00 | win 0.00 |
| ptp4l-linreg | win 0.04 | win 0.03 | win 0.02 | win 0.02 | win 0.04 | win 0.00 | win 0.02 | win 0.03 | win 0.00 | win 0.00 |
| ptp4l-twin | win 0.05 | win 0.05 | win 0.05 | win 0.05 | win 0.05 | win 0.00 | win 0.03 | win 0.04 | win 0.00 | win 0.00 |
| ptpd | win 0.05 | win 0.02 | win 0.02 | win 0.02 | win 0.02 | win 0.01 | win 0.08 | win 0.02 | win 0.00 | win 0.00 |
| statime | win 0.06 | win 0.01 | win 0.00 | win 0.00 | win 0.01 | win 0.00 | win 0.01 | win 0.02 | win 0.00 | win 0.00 |

The twins (ptp4l against itself): median 1.13, p99 0.92, p99.9 0.97, max 0.97, rms 1.01, tdev1 0.99, tdev8 0.90, tdev64 0.90.

#### events

5 rounds. The leader's time steps 3 s; the followers' links are down 30 s; a better leader comes, 200 µs off, and dies; the first leader dies (holdover).

| follower | step | link: worst | link: back | to better | back to first | holdover 60 s | holdover 300 s | crashed |
|---|---|---|---|---|---|---|---|---|
| anyway | 8.3 s | 7.64 µs | 14.4 s | 10.2 s | 10.3 s | 8.07 µs | 32.36 µs | - |
| anyway-main | 9.2 s | 12.49 µs | 10.5 s | 9.3 s | 11.2 s | 15.13 µs | 21.13 µs | - |
| anyway-swnoise2 | 9.2 s | 6.29 µs | 12.3 s | 9.3 s | 11.2 s | 7.72 µs | 27.70 µs | - |
| ppsi | never | 71.89 µs | never | 84.3 s | never | 54.41 µs | 207.46 µs | - |
| ptp4l | 37.0 s | 13.53 µs | 0.0 s | 47.2 s | 46.0 s | 20.20 µs | 117.91 µs | - |
| ptp4l-linreg | 0.7 s | 11.33 µs | 0.0 s | 10.9 s | 10.6 s | 59.47 µs | 342.28 µs | - |
| ptp4l-twin | 37.0 s | 9.50 µs | 0.0 s | 46.6 s | 45.8 s | 37.59 µs | 178.31 µs | - |
| ptpd | never | 65.14 µs | never | 77.5 s | never | 542.64 µs | 5.82 ms | - |
| statime | 0.0 s | 7.95 µs | 9.0 s | 8.6 s | 8.7 s | 8.03 µs | 9.85 µs | - |

**events: anyway against each** (median ratio of ours to theirs)

| against | step | link: worst | link: back | to better | back to first | holdover 60 s | holdover 300 s |
|---|---|---|---|---|---|---|---|
| anyway-main | tie 0.89 | win 0.31 | tie 0.01 | tie 1.01 | tie 0.99 | win 0.39 | tie 0.99 |
| anyway-swnoise2 | tie 0.90 | tie 0.85 | tie 1.00 | tie 1.01 | tie 0.99 | tie 1.05 | tie 1.58 |
| ppsi | win 0.00 | win 0.10 | win 0.00 | win 0.11 | win 0.00 | win 0.23 | win 0.15 |
| ptp4l | win 0.22 | win 0.56 | LOSS >100 | win 0.22 | win 0.23 | tie 0.68 | win 0.30 |
| ptp4l-linreg | LOSS 11.70 | win 0.43 | tie >100 | tie 0.88 | tie 1.00 | win 0.23 | win 0.14 |
| ptp4l-twin | win 0.22 | win 0.54 | LOSS >100 | win 0.22 | win 0.22 | win 0.18 | win 0.11 |
| ptpd | win 0.00 | win 0.09 | win 0.00 | win 0.12 | win 0.00 | win 0.02 | win 0.01 |
| statime | LOSS >100 | LOSS 1.13 | tie 1.60 | tie 1.08 | tie 1.18 | tie 1.22 | LOSS 3.29 |

### Leaders

How well the followers track each leader.

| leader | round | mean Sync interval ms | interval off, median | p99 | origin less arrival: scatter, median | p99 |
|---|---|---|---|---|---|---|
| anyway | 1 | 126.042 | 928.76 µs | 3.32 ms | 1.37 µs | 6.13 µs |
| anyway | 2 | 125.836 | 590.26 µs | 3.21 ms | 2.27 µs | 12.25 µs |
| anyway | 3 | 125.912 | 737.93 µs | 3.04 ms | 2.38 µs | 14.12 µs |
| anyway | 4 | 126.127 | 1.07 ms | 3.54 ms | 1.21 µs | 6.27 µs |
| anyway | 5 | 126.079 | 974.00 µs | 3.40 ms | 2.34 µs | 15.00 µs |
| ptp4l | 1 | 125.465 | 40.53 µs | 5.13 ms | 1.81 µs | 11.48 µs |
| ptp4l | 2 | 125.326 | 37.51 µs | 4.11 ms | 2.49 µs | 14.32 µs |
| ptp4l | 3 | 125.330 | 36.42 µs | 4.11 ms | 1.55 µs | 8.57 µs |
| ptp4l | 4 | 125.611 | 43.66 µs | 6.95 ms | 2.01 µs | 10.86 µs |
| ptp4l | 5 | 125.520 | 45.37 µs | 5.45 ms | 2.02 µs | 10.34 µs |
| ptpd | 1 | 125.000 | 133.73 µs | 7.25 ms | 3.25 µs | 18.82 µs |
| ptpd | 2 | 125.000 | 25.36 µs | 7.04 ms | 2.69 µs | 12.76 µs |
| ptpd | 3 | 125.000 | 223.96 µs | 7.30 ms | 1.66 µs | 9.99 µs |
| ptpd | 4 | 124.998 | 122.30 µs | 8.59 ms | 3.67 µs | 19.95 µs |
| ptpd | 5 | 124.999 | 205.88 µs | 6.02 ms | 3.19 µs | 22.11 µs |
| statime | 1 | 126.384 | 1.26 ms | 4.74 ms | 2.40 µs | 16.21 µs |
| statime | 2 | 126.256 | 1.22 ms | 4.25 ms | 2.10 µs | 11.13 µs |
| statime | 3 | 126.449 | 1.27 ms | 5.44 ms | 1.54 µs | 9.36 µs |
| statime | 4 | 126.526 | 1.26 ms | 6.50 ms | 2.82 µs | 16.71 µs |
| statime | 5 | 126.383 | 1.23 ms | 5.19 ms | 2.35 µs | 15.59 µs |
| ppsi | 1 | 125.213 | 13.14 ms | 25.41 ms | 4.05 µs | 22.77 µs |
| ppsi | 2 | 125.043 | 12.26 ms | 24.79 ms | 4.71 µs | 22.22 µs |
| ppsi | 3 | 125.605 | 12.57 ms | 25.43 ms | 3.06 µs | 13.69 µs |
| ppsi | 4 | 125.397 | 12.55 ms | 25.97 ms | 4.50 µs | 18.12 µs |
| ppsi | 5 | 124.995 | 12.75 ms | 25.10 ms | 3.80 µs | 17.87 µs |

median of the error, follower across, leader down:

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptp4l-twin | ptpd | statime |
|---|---|---|---|---|---|---|---|---|---|
| anyway | 5.37 µs | 12.60 µs | 2.35 µs | 107.44 µs | 2.87 µs | 3.50 µs | 5.66 µs | 11.45 µs | 4.17 µs |
| ptp4l | 3.09 µs | 22.34 µs | 2.29 µs | 5.81 µs | 6.42 µs | 5.29 µs | 3.07 µs | 95.57 µs | 3.65 µs |
| ptpd | 3.09 µs | 21.27 µs | 3.12 µs | 196.07 µs | 1.91 µs | 5.44 µs | 5.36 µs | 212.39 µs | 4.25 µs |
| statime | 3.61 µs | 22.30 µs | 3.02 µs | 6.28 µs | 2.88 µs | 2.23 µs | 3.84 µs | 4.30 µs | 8.26 µs |
| ppsi | 3.07 µs | 28.37 µs | 3.75 µs | 223.30 µs | 2.98 µs | 4.58 µs | 1.75 µs | 14.19 µs | 2.26 µs |

p99 of the error, follower across, leader down:

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptp4l-twin | ptpd | statime |
|---|---|---|---|---|---|---|---|---|---|
| anyway | 10.55 µs | 18.47 µs | 7.39 µs | 612.58 µs | 6.11 µs | 11.12 µs | 8.52 µs | 56.36 µs | 7.33 µs |
| ptp4l | 9.43 µs | 27.50 µs | 6.50 µs | 56.02 µs | 8.84 µs | 11.44 µs | 6.72 µs | 473.17 µs | 9.77 µs |
| ptpd | 9.79 µs | 27.90 µs | 10.11 µs | 1.10 ms | 6.90 µs | 11.13 µs | 9.11 µs | 1.15 ms | 8.21 µs |
| statime | 10.14 µs | 26.09 µs | 8.64 µs | 32.54 µs | 6.21 µs | 9.89 µs | 7.77 µs | 9.28 µs | 11.27 µs |
| ppsi | 9.25 µs | 40.58 µs | 11.07 µs | 1.16 ms | 10.33 µs | 17.08 µs | 6.51 µs | 67.40 µs | 8.15 µs |

mean of the error, follower across, leader down:

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptp4l-twin | ptpd | statime |
|---|---|---|---|---|---|---|---|---|---|
| anyway | 5.35 µs | -13.09 µs | 1.88 µs | -110.34 µs | 2.90 µs | 3.34 µs | 5.64 µs | 5.72 µs | 4.21 µs |
| ptp4l | 2.00 µs | -21.22 µs | -0.70 µs | 4.42 µs | 6.34 µs | 5.16 µs | 3.02 µs | 145.31 µs | 3.82 µs |
| ptpd | 1.82 µs | -21.34 µs | 1.44 µs | -150.85 µs | 1.85 µs | 5.37 µs | 5.64 µs | -144.81 µs | 4.68 µs |
| statime | 3.46 µs | -22.04 µs | 2.78 µs | -4.58 µs | 2.80 µs | 0.76 µs | 3.72 µs | 4.70 µs | 8.23 µs |
| ppsi | 0.38 µs | -28.45 µs | -3.96 µs | -349.93 µs | -2.84 µs | -4.12 µs | 0.31 µs | -10.81 µs | -1.36 µs |

**as leader, by its followers: anyway against each** (median ratio of ours to theirs)

| against | ptp4l median | ptp4l p99 | statime median | statime p99 |
|---|---|---|---|---|
| ptp4l | tie 1.03 | tie 0.88 | tie 1.26 | tie 0.65 |
| ptpd | tie 0.92 | tie 0.99 | tie 0.85 | tie 1.23 |
| statime | tie 0.62 | tie 0.80 | win 0.47 | win 0.70 |
| ppsi | LOSS 1.17 | tie 0.83 | tie 0.95 | tie 0.90 |

### Interoperability

Whether the follower (column) is within 200 µs of the leader (row) for the last 15 s of 75.

**default rates, E2E**

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptpd | statime |
|---|---|---|---|---|---|---|---|---|
| anyway | yes | yes | yes | yes | yes | yes | yes | yes |
| ppsi | yes | yes | yes | · | no (37000.44 ms) | · | · | · |
| ptp4l | yes | yes | yes | no (215.76 µs) | yes | yes | yes | yes |
| ptpd | yes | yes | yes | · | yes | · | · | · |
| statime | yes | yes | yes | · | yes | · | · | · |

**default rates, P2P**

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptpd | statime |
|---|---|---|---|---|---|---|---|---|
| anyway | yes | yes | yes | yes | yes | yes | yes | yes |
| ppsi | yes | yes | yes | · | no (36999.73 ms) | · | · | · |
| ptp4l | yes | yes | yes | yes | yes | yes | yes | yes |
| ptpd | yes | yes | yes | · | yes | · | · | · |
| statime | yes | yes | yes | · | yes | · | · | · |

**media rates, E2E**

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptpd | statime |
|---|---|---|---|---|---|---|---|---|
| anyway | yes | yes | yes | yes | yes | yes | yes | yes |
| ppsi | yes | yes | yes | · | no (931.80 µs) | · | · | · |
| ptp4l | yes | yes | yes | yes | yes | yes | yes | yes |
| ptpd | yes | yes | yes | · | yes | · | · | · |
| statime | yes | yes | yes | · | yes | · | · | · |

**media rates, P2P**

| leader | anyway | anyway-main | anyway-swnoise2 | ppsi | ptp4l | ptp4l-linreg | ptpd | statime |
|---|---|---|---|---|---|---|---|---|
| anyway | yes | yes | yes | yes | yes | yes | yes | yes |
| ppsi | yes | yes | yes | · | no (630.06 µs) | · | · | · |
| ptp4l | yes | yes | yes | yes | yes | yes | no (258.42 µs) | yes |
| ptpd | yes | yes | yes | · | yes | · | · | · |
| statime | yes | yes | yes | · | yes | · | · | · |

### Elections

Two clocks that may lead; the better is killed after 45 s. The last column: from the better's last Sync.

| better over other | only the better announces | the other's first Sync |
|---|---|---|
| anyway over anyway | yes | 6.0 s |
| anyway over anyway | yes | 5.9 s |
| anyway over ppsi | yes | 5.1 s |
| ppsi over anyway | yes | 10.6 s |
| anyway over ptp4l | yes | 5.8 s |
| ptp4l over anyway | yes | 7.6 s |
| anyway over ptpd | yes | 2.3 s |
| ptpd over anyway | yes | 8.8 s |
| anyway over statime | yes | 7.2 s |
| statime over anyway | yes | 9.4 s |
| ptp4l over ptpd | yes | 5.3 s |
| ptpd over ptp4l | yes | 6.9 s |
| ptp4l over statime | yes | 5.2 s |
| statime over ptp4l | yes | 5.8 s |

#### Hostile messages, anyway leading

The largest |error| during each phase and the 12 s after it; the median over the rounds. *dead*: the program ended.

| follower | quiet, before | corpus | corpus-our-domain | mutated | truncated | bad-tlv-length | steps-removed-255 | one-better-announce | other-domain-flood | silent-better-leader | forged-delay-resp-interval |
|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 5.16 µs | 5.13 µs | 6.68 µs | 5.93 µs | 5.66 µs | 5.67 µs | 5.39 µs | 7.16 µs | 3.98 µs | 9.65 µs | 24.99 µs |
| anyway-main | 15.15 µs | 13.22 µs | 12.61 µs | 13.74 µs | 15.08 µs | 14.84 µs | 13.04 µs | 14.82 µs | 11.27 µs | 17.85 µs | 69.04 µs |
| anyway-swnoise2 | 8.55 µs | 8.30 µs | 3.51 µs | 3.71 µs | 8.53 µs | 6.45 µs | 5.77 µs | 3.94 µs | 4.71 µs | 4.42 µs | 34.51 µs |
| ppsi | 1.99 ms | 1.40 ms | 23899000.12 ms | 139.83 µs | 112.07 µs | 81.11 µs | 96.31 µs | 101.45 µs | 102.98 µs | 79.24 µs | 92.21 µs |
| ptp4l | 4.62 µs | 2.71 µs | 9.18 µs | 26.51 µs | 6.87 µs | 4.51 µs | 3.88 µs | 4.39 µs | 7.02 µs | 17.52 µs | 15.30 µs |
| ptp4l-linreg | 11.23 µs | 16.60 µs | 110.07 µs | 16.24 µs | 9.77 µs | 10.22 µs | 9.49 µs | 10.44 µs | 9.97 µs | 64.05 µs | 12.41 µs |
| ptp4l-twin | 5.66 µs | 5.63 µs | 4.84 µs | 26.67 µs | 10.02 µs | 4.75 µs | 5.80 µs | 6.01 µs | 7.80 µs | 22.00 µs | 16.04 µs |
| ptpd | 53.23 µs | 41.82 µs | 67.94 µs | 2506791646351.10 ms | 87.72 µs | 82.95 µs | 71.84 µs | 95.53 µs | 96.82 µs | 75.88 µs | 89.37 µs |
| statime | 3.52 µs | 7.08 µs | 42.32 µs | 42.75 µs | 5.43 µs | 1.78 µs | 2.00 µs | 2.27 µs | 9.41 µs | 14.50 µs | 43.27 µs |

#### Hostile messages, ptp4l leading

The largest |error| during each phase and the 12 s after it; the median over the rounds. *dead*: the program ended.

| follower | quiet, before | corpus | corpus-our-domain | mutated | truncated | bad-tlv-length | steps-removed-255 | one-better-announce | other-domain-flood | silent-better-leader | forged-delay-resp-interval |
|---|---|---|---|---|---|---|---|---|---|---|---|
| anyway | 5.87 µs | 7.42 µs | 21.01 µs | 36.64 µs | 49.75 µs | 19.43 µs | 6.96 µs | 5.94 µs | 8.12 µs | 24.30 µs | 55.06 µs |
| anyway-main | 28.34 µs | 28.44 µs | 24.62 µs | 48.51 µs | 43.07 µs | 29.47 µs | 23.94 µs | 21.74 µs | 26.55 µs | 42.27 µs | 29.84 µs |
| anyway-swnoise2 | 4.63 µs | 7.97 µs | 16.81 µs | 59.32 µs | 79.75 µs | 12.95 µs | 5.52 µs | 5.88 µs | 13.10 µs | 18.57 µs | 52.52 µs |
| ppsi | 88.73 µs | 70.97 µs | 336.75 µs | 313.99 µs | 149.73 µs | 149.89 µs | 135.52 µs | 162.82 µs | 161.71 µs | 128.69 µs | 143.61 µs |
| ptp4l | 6.39 µs | 27.26 µs | 59.31 µs | 152.47 µs | 165.30 µs | 9.63 µs | 7.14 µs | 5.46 µs | 8.40 µs | 12.53 µs | 9.84 µs |
| ptp4l-linreg | 7.75 µs | 110.15 µs | 218.01 µs | 326.01 µs | 332.73 µs | 6.88 µs | 5.24 µs | 5.40 µs | 12.85 µs | 16.95 µs | 7.63 µs |
| ptp4l-twin | 5.99 µs | 26.27 µs | 49.94 µs | 146.20 µs | 150.91 µs | 13.42 µs | 10.38 µs | 7.42 µs | 8.20 µs | 12.68 µs | 10.34 µs |
| ptpd | 800.62 µs | 574.55 µs | 457.82 µs | 2506791636256.74 ms | 151.94 µs | 150.30 µs | 121.53 µs | 169.90 µs | 168.88 µs | 141.55 µs | 153.47 µs |
| statime | 6.56 µs | 40.93 µs | 528.17 µs | 1.00 ms | 205.65 µs | 5.79 µs | 6.80 µs | 7.20 µs | 8.03 µs | 42.45 µs | 68.17 µs |

### A crowd of followers

| leader | followers | round | answered | median µs | p99 µs |
|---|---|---|---|---|---|
| anyway | 100 | 1 | 100.0 % | 43 | 560 |
| anyway | 100 | 2 | 100.0 % | 43 | 1883 |
| anyway | 100 | 3 | 100.0 % | 42 | 1085 |
| anyway | 1000 | 1 | 100.0 % | 24 | 572 |
| anyway | 1000 | 2 | 100.0 % | 22 | 747 |
| anyway | 1000 | 3 | 100.0 % | 33 | 1535 |
| anyway | 5000 | 1 | 22.6 % | 58 | 850 |
| anyway | 5000 | 2 | 22.6 % | 23 | 247 |
| anyway | 5000 | 3 | 22.6 % | 159 | 3745 |
| ppsi | 100 | 1 | 67.4 % | 46 | 842 |
| ppsi | 100 | 2 | 70.1 % | 54 | 2208 |
| ppsi | 100 | 3 | 74.4 % | 111 | 4960 |
| ppsi | 1000 | 1 | 100.0 % | 19 | 419 |
| ppsi | 1000 | 2 | 100.0 % | 20 | 412 |
| ppsi | 1000 | 3 | 100.0 % | 56 | 3007 |
| ppsi | 5000 | 1 | 100.0 % | 125 | 7067 |
| ppsi | 5000 | 2 | 100.0 % | 379 | 5789 |
| ppsi | 5000 | 3 | 100.0 % | 269 | 4276 |
| ptp4l | 100 | 1 | 100.0 % | 46 | 550 |
| ptp4l | 100 | 2 | 100.0 % | 51 | 900 |
| ptp4l | 100 | 3 | 100.0 % | 43 | 717 |
| ptp4l | 1000 | 1 | 100.0 % | 21 | 1050 |
| ptp4l | 1000 | 2 | 100.0 % | 50 | 3779 |
| ptp4l | 1000 | 3 | 100.0 % | 32 | 2513 |
| ptp4l | 5000 | 1 | 100.0 % | 65 | 1136 |
| ptp4l | 5000 | 2 | 100.0 % | 24 | 1298 |
| ptp4l | 5000 | 3 | 100.0 % | 211 | 5496 |
| ptpd | 100 | 1 | 100.0 % | 42 | 1101 |
| ptpd | 100 | 2 | 100.0 % | 55 | 1811 |
| ptpd | 100 | 3 | 100.0 % | 79 | 2241 |
| ptpd | 1000 | 1 | 99.7 % | 23 | 474 |
| ptpd | 1000 | 2 | 99.7 % | 37 | 3990 |
| ptpd | 1000 | 3 | 99.7 % | 60 | 3212 |
| ptpd | 5000 | 1 | 99.8 % | 128 | 8137 |
| ptpd | 5000 | 2 | 99.8 % | 22 | 1057 |
| ptpd | 5000 | 3 | 99.8 % | 434 | 6920 |
| statime | 100 | 1 | 100.0 % | 63 | 1076 |
| statime | 100 | 2 | 100.0 % | 83 | 2068 |
| statime | 100 | 3 | 100.0 % | 120 | 1732 |
| statime | 1000 | 1 | 100.0 % | 27 | 518 |
| statime | 1000 | 2 | 100.0 % | 41 | 2836 |
| statime | 1000 | 3 | 100.0 % | 87 | 3562 |
| statime | 5000 | 1 | 100.0 % | 147 | 5786 |
| statime | 5000 | 2 | 100.0 % | 22 | 896 |
| statime | 5000 | 3 | 100.0 % | 530 | 7273 |

### By the pass rule

| against | anyway | wins | ties | losses | lost |
|---|---|---|---|---|---|
| anyway-main | **falls short** | 26 | 10 | 1 | loss-8 lock 100 µs |
| anyway-swnoise2 | **falls short** | 6 | 23 | 8 | quiet-1 median, pdv-8 median, pdv-8 p99, pdv-8 p99.9, loss-8 median, load-8 median, load-8 p99, load-8 p99.9 |
| ppsi | **falls short** | 35 | 1 | 1 | loss-8 lock 100 µs |
| ptp4l | **falls short** | 28 | 5 | 4 | quiet-1 p99, quiet-1 p99.9, loss-8 p99, events link: back |
| ptp4l-linreg | **falls short** | 20 | 11 | 6 | quiet-1 p99, quiet-1 p99.9, quiet-1 lock 100 µs, quiet-1 lock 20 µs, quiet-8 lock 20 µs, events step |
| ptp4l-twin | **falls short** | 29 | 7 | 1 | events link: back |
| ptpd | **exceeds** | 37 | 0 | 0 | - |
| statime | **falls short** | 10 | 20 | 7 | quiet-8 lock 20 µs, pdv-8 median, loss-8 lock 100 µs, asym-8 lock 20 µs, events step, events link: worst, events holdover 300 s |

### Every steady run

| scenario | round | follower | median | p99 | p99.9 | max | signed mean |
|---|---|---|---|---|---|---|---|
| quiet-1 | 1 | anyway | 7.70 µs | 11.61 µs | 11.79 µs | 11.79 µs | 7.38 µs |
| quiet-1 | 1 | anyway-main | 20.27 µs | 33.00 µs | 34.88 µs | 35.04 µs | -19.97 µs |
| quiet-1 | 1 | anyway-swnoise2 | 2.59 µs | 9.02 µs | 9.34 µs | 9.35 µs | 0.89 µs |
| quiet-1 | 1 | ppsi | 30.17 µs | 113.01 µs | 116.13 µs | 116.35 µs | 40.67 µs |
| quiet-1 | 1 | ptp4l | 3.09 µs | 5.97 µs | 6.56 µs | 6.65 µs | 2.97 µs |
| quiet-1 | 1 | ptp4l-linreg | 6.19 µs | 8.14 µs | 8.29 µs | 8.30 µs | 6.11 µs |
| quiet-1 | 1 | ptp4l-twin | 5.53 µs | 8.73 µs | 9.22 µs | 9.29 µs | 5.53 µs |
| quiet-1 | 1 | ptpd | 382.83 µs | 1.94 ms | 1.99 ms | 2.00 ms | -583.99 µs |
| quiet-1 | 1 | statime | 7.38 µs | 9.59 µs | 9.65 µs | 9.65 µs | 7.58 µs |
| quiet-1 | 2 | anyway | 2.04 µs | 5.26 µs | 5.43 µs | 5.43 µs | 1.92 µs |
| quiet-1 | 2 | anyway-main | 13.73 µs | 17.13 µs | 17.36 µs | 17.37 µs | -13.63 µs |
| quiet-1 | 2 | anyway-swnoise2 | 1.39 µs | 6.98 µs | 7.28 µs | 7.28 µs | 1.37 µs |
| quiet-1 | 2 | ppsi | 9.52 µs | 58.17 µs | 60.17 µs | 60.28 µs | -5.47 µs |
| quiet-1 | 2 | ptp4l | 3.26 µs | 5.05 µs | 5.30 µs | 5.30 µs | 3.23 µs |
| quiet-1 | 2 | ptp4l-linreg | 0.89 µs | 2.42 µs | 2.76 µs | 2.79 µs | 0.26 µs |
| quiet-1 | 2 | ptp4l-twin | 5.55 µs | 7.33 µs | 7.45 µs | 7.46 µs | 5.49 µs |
| quiet-1 | 2 | ptpd | 60.94 µs | 269.14 µs | 277.07 µs | 277.70 µs | 87.30 µs |
| quiet-1 | 2 | statime | 5.01 µs | 6.02 µs | 6.07 µs | 6.08 µs | 5.04 µs |
| quiet-1 | 3 | anyway | 2.59 µs | 8.10 µs | 8.63 µs | 8.66 µs | 1.90 µs |
| quiet-1 | 3 | anyway-main | 17.61 µs | 20.72 µs | 20.82 µs | 20.82 µs | -17.40 µs |
| quiet-1 | 3 | anyway-swnoise2 | 2.56 µs | 8.24 µs | 8.73 µs | 8.76 µs | 2.95 µs |
| quiet-1 | 3 | ppsi | 8.00 µs | 15.53 µs | 15.81 µs | 15.82 µs | 9.07 µs |
| quiet-1 | 3 | ptp4l | 1.06 µs | 3.19 µs | 4.28 µs | 4.37 µs | 0.51 µs |
| quiet-1 | 3 | ptp4l-linreg | 5.48 µs | 6.80 µs | 6.96 µs | 6.98 µs | 5.37 µs |
| quiet-1 | 3 | ptp4l-twin | 6.45 µs | 9.42 µs | 10.11 µs | 10.15 µs | 6.55 µs |
| quiet-1 | 3 | ptpd | 43.60 µs | 236.24 µs | 243.32 µs | 243.83 µs | -67.86 µs |
| quiet-1 | 3 | statime | 9.31 µs | 10.68 µs | 10.76 µs | 10.76 µs | 9.28 µs |
| quiet-1 | 4 | anyway | 2.77 µs | 8.84 µs | 9.16 µs | 9.17 µs | -0.83 µs |
| quiet-1 | 4 | anyway-main | 12.93 µs | 19.55 µs | 20.15 µs | 20.16 µs | -12.27 µs |
| quiet-1 | 4 | anyway-swnoise2 | 2.93 µs | 12.59 µs | 12.87 µs | 12.89 µs | -0.14 µs |
| quiet-1 | 4 | ppsi | 13.65 µs | 27.52 µs | 27.81 µs | 27.82 µs | 15.32 µs |
| quiet-1 | 4 | ptp4l | 7.90 µs | 9.35 µs | 9.50 µs | 9.52 µs | 7.50 µs |
| quiet-1 | 4 | ptp4l-linreg | 5.18 µs | 7.33 µs | 7.42 µs | 7.42 µs | 5.23 µs |
| quiet-1 | 4 | ptp4l-twin | 5.82 µs | 7.54 µs | 8.03 µs | 8.05 µs | 5.38 µs |
| quiet-1 | 4 | ptpd | 159.27 µs | 791.95 µs | 815.69 µs | 817.45 µs | 238.52 µs |
| quiet-1 | 4 | statime | 4.83 µs | 6.12 µs | 6.16 µs | 6.16 µs | 4.82 µs |
| quiet-1 | 5 | anyway | 7.27 µs | 11.83 µs | 12.08 µs | 12.09 µs | 7.43 µs |
| quiet-1 | 5 | anyway-main | 27.25 µs | 33.28 µs | 33.53 µs | 33.53 µs | -27.61 µs |
| quiet-1 | 5 | anyway-swnoise2 | 5.37 µs | 12.09 µs | 13.00 µs | 13.07 µs | 5.43 µs |
| quiet-1 | 5 | ppsi | 24.38 µs | 61.54 µs | 62.30 µs | 62.35 µs | 27.91 µs |
| quiet-1 | 5 | ptp4l | 3.98 µs | 6.63 µs | 7.67 µs | 7.73 µs | 3.93 µs |
| quiet-1 | 5 | ptp4l-linreg | 2.20 µs | 5.90 µs | 6.08 µs | 6.08 µs | 1.96 µs |
| quiet-1 | 5 | ptp4l-twin | 5.45 µs | 8.30 µs | 9.52 µs | 9.64 µs | 5.39 µs |
| quiet-1 | 5 | ptpd | 111.09 µs | 536.08 µs | 551.74 µs | 552.88 µs | 162.27 µs |
| quiet-1 | 5 | statime | 1.31 µs | 4.65 µs | 4.77 µs | 4.77 µs | 1.59 µs |
| quiet-8 | 1 | anyway | 6.13 µs | 8.54 µs | 8.57 µs | 8.57 µs | 5.64 µs |
| quiet-8 | 1 | anyway-main | 21.89 µs | 25.91 µs | 26.03 µs | 26.04 µs | -20.91 µs |
| quiet-8 | 1 | anyway-swnoise2 | 2.19 µs | 7.06 µs | 7.17 µs | 7.17 µs | 1.58 µs |
| quiet-8 | 1 | ppsi | 30.61 µs | 95.48 µs | 97.69 µs | 97.92 µs | 38.77 µs |
| quiet-8 | 1 | ptp4l | 8.86 µs | 11.57 µs | 12.30 µs | 12.33 µs | 8.71 µs |
| quiet-8 | 1 | ptp4l-linreg | 4.26 µs | 10.94 µs | 14.91 µs | 15.60 µs | 4.07 µs |
| quiet-8 | 1 | ptp4l-twin | 5.53 µs | 8.80 µs | 8.98 µs | 9.02 µs | 5.31 µs |
| quiet-8 | 1 | ptpd | 182.87 µs | 932.90 µs | 960.74 µs | 962.88 µs | 279.32 µs |
| quiet-8 | 1 | statime | 0.90 µs | 6.23 µs | 6.43 µs | 6.43 µs | 0.78 µs |
| quiet-8 | 2 | anyway | 1.40 µs | 4.15 µs | 4.21 µs | 4.21 µs | 0.62 µs |
| quiet-8 | 2 | anyway-main | 13.48 µs | 19.90 µs | 20.07 µs | 20.08 µs | -13.75 µs |
| quiet-8 | 2 | anyway-swnoise2 | 2.27 µs | 13.60 µs | 13.85 µs | 13.85 µs | -1.43 µs |
| quiet-8 | 2 | ppsi | 8.08 µs | 68.30 µs | 70.54 µs | 70.75 µs | -12.66 µs |
| quiet-8 | 2 | ptp4l | 1.72 µs | 5.43 µs | 5.78 µs | 5.79 µs | 1.79 µs |
| quiet-8 | 2 | ptp4l-linreg | 4.27 µs | 12.54 µs | 12.93 µs | 13.53 µs | 4.33 µs |
| quiet-8 | 2 | ptp4l-twin | 5.02 µs | 8.95 µs | 9.31 µs | 9.33 µs | 5.08 µs |
| quiet-8 | 2 | ptpd | 240.42 µs | 1.28 ms | 1.32 ms | 1.32 ms | -374.56 µs |
| quiet-8 | 2 | statime | 1.80 µs | 4.58 µs | 4.71 µs | 4.72 µs | 1.47 µs |
| quiet-8 | 3 | anyway | 2.01 µs | 4.76 µs | 4.86 µs | 4.87 µs | 2.10 µs |
| quiet-8 | 3 | anyway-main | 23.34 µs | 27.82 µs | 27.89 µs | 27.89 µs | -23.69 µs |
| quiet-8 | 3 | anyway-swnoise2 | 5.74 µs | 10.81 µs | 10.99 µs | 11.00 µs | 5.66 µs |
| quiet-8 | 3 | ppsi | 15.69 µs | 39.76 µs | 41.19 µs | 41.28 µs | 19.71 µs |
| quiet-8 | 3 | ptp4l | 8.15 µs | 9.94 µs | 10.06 µs | 10.08 µs | 8.16 µs |
| quiet-8 | 3 | ptp4l-linreg | 4.90 µs | 10.11 µs | 13.27 µs | 14.01 µs | 4.89 µs |
| quiet-8 | 3 | ptp4l-twin | 1.06 µs | 3.39 µs | 3.74 µs | 3.81 µs | 0.24 µs |
| quiet-8 | 3 | ptpd | 306.93 µs | 1.60 ms | 1.64 ms | 1.65 ms | -473.85 µs |
| quiet-8 | 3 | statime | 4.64 µs | 7.13 µs | 7.22 µs | 7.22 µs | 4.43 µs |
| quiet-8 | 4 | anyway | 1.48 µs | 5.24 µs | 5.31 µs | 5.32 µs | 0.01 µs |
| quiet-8 | 4 | anyway-main | 11.39 µs | 14.56 µs | 14.64 µs | 14.64 µs | -11.30 µs |
| quiet-8 | 4 | anyway-swnoise2 | 3.19 µs | 7.83 µs | 7.89 µs | 7.92 µs | 2.91 µs |
| quiet-8 | 4 | ppsi | 6.23 µs | 53.39 µs | 54.70 µs | 54.93 µs | -9.42 µs |
| quiet-8 | 4 | ptp4l | 2.21 µs | 6.10 µs | 6.39 µs | 6.43 µs | 2.20 µs |
| quiet-8 | 4 | ptp4l-linreg | 7.57 µs | 12.12 µs | 15.74 µs | 15.81 µs | 7.45 µs |
| quiet-8 | 4 | ptp4l-twin | 3.62 µs | 6.79 µs | 7.15 µs | 7.20 µs | 3.55 µs |
| quiet-8 | 4 | ptpd | 106.40 µs | 516.14 µs | 531.98 µs | 533.14 µs | 158.84 µs |
| quiet-8 | 4 | statime | 6.66 µs | 9.98 µs | 10.01 µs | 10.02 µs | 6.64 µs |
| quiet-8 | 5 | anyway | 3.50 µs | 5.85 µs | 5.89 µs | 5.89 µs | 3.19 µs |
| quiet-8 | 5 | anyway-main | 23.62 µs | 27.98 µs | 28.11 µs | 28.11 µs | -23.42 µs |
| quiet-8 | 5 | anyway-swnoise2 | 4.89 µs | 8.03 µs | 8.09 µs | 8.09 µs | 4.26 µs |
| quiet-8 | 5 | ppsi | 14.77 µs | 54.88 µs | 57.93 µs | 58.12 µs | 21.00 µs |
| quiet-8 | 5 | ptp4l | 1.15 µs | 4.50 µs | 5.54 µs | 5.66 µs | 0.30 µs |
| quiet-8 | 5 | ptp4l-linreg | 3.82 µs | 10.84 µs | 12.28 µs | 15.37 µs | 3.40 µs |
| quiet-8 | 5 | ptp4l-twin | 5.63 µs | 8.47 µs | 9.47 µs | 9.58 µs | 5.47 µs |
| quiet-8 | 5 | ptpd | 202.04 µs | 1.02 ms | 1.05 ms | 1.05 ms | 308.22 µs |
| quiet-8 | 5 | statime | 8.04 µs | 9.97 µs | 10.02 µs | 10.02 µs | 8.13 µs |
| pdv-8 | 1 | anyway | 3.42 µs | 9.65 µs | 9.68 µs | 9.68 µs | -2.20 µs |
| pdv-8 | 1 | anyway-main | 29.89 µs | 45.75 µs | 46.13 µs | 46.15 µs | -30.35 µs |
| pdv-8 | 1 | anyway-swnoise2 | 4.07 µs | 8.81 µs | 8.90 µs | 8.91 µs | 1.18 µs |
| pdv-8 | 1 | ppsi | 42.96 µs | 109.16 µs | 110.91 µs | 111.11 µs | 46.26 µs |
| pdv-8 | 1 | ptp4l | 8.04 µs | 37.03 µs | 45.08 µs | 45.30 µs | -5.23 µs |
| pdv-8 | 1 | ptp4l-linreg | 17.36 µs | 65.58 µs | 74.64 µs | 75.11 µs | -6.59 µs |
| pdv-8 | 1 | ptp4l-twin | 9.35 µs | 36.22 µs | 43.98 µs | 44.55 µs | -4.70 µs |
| pdv-8 | 1 | ptpd | 574.12 µs | 2.23 ms | 2.28 ms | 2.29 ms | -768.05 µs |
| pdv-8 | 1 | statime | 2.56 µs | 8.99 µs | 9.11 µs | 9.12 µs | -2.25 µs |
| pdv-8 | 2 | anyway | 8.62 µs | 14.40 µs | 14.52 µs | 14.52 µs | 9.15 µs |
| pdv-8 | 2 | anyway-main | 24.27 µs | 65.57 µs | 73.64 µs | 73.77 µs | -25.30 µs |
| pdv-8 | 2 | anyway-swnoise2 | 3.04 µs | 18.23 µs | 18.73 µs | 18.75 µs | 0.57 µs |
| pdv-8 | 2 | ppsi | 52.73 µs | 107.25 µs | 112.33 µs | 112.87 µs | 53.14 µs |
| pdv-8 | 2 | ptp4l | 11.60 µs | 48.74 µs | 54.74 µs | 54.85 µs | -5.82 µs |
| pdv-8 | 2 | ptp4l-linreg | 18.16 µs | 71.58 µs | 78.04 µs | 78.45 µs | -13.06 µs |
| pdv-8 | 2 | ptp4l-twin | 15.25 µs | 48.22 µs | 53.07 µs | 53.31 µs | -13.19 µs |
| pdv-8 | 2 | ptpd | 257.58 µs | 704.70 µs | 724.89 µs | 726.53 µs | -304.53 µs |
| pdv-8 | 2 | statime | 7.49 µs | 14.10 µs | 14.25 µs | 14.26 µs | 6.05 µs |
| pdv-8 | 3 | anyway | 11.08 µs | 14.02 µs | 14.26 µs | 14.27 µs | 10.79 µs |
| pdv-8 | 3 | anyway-main | 23.78 µs | 44.74 µs | 44.97 µs | 44.98 µs | -25.91 µs |
| pdv-8 | 3 | anyway-swnoise2 | 7.75 µs | 12.19 µs | 12.35 µs | 12.35 µs | 7.15 µs |
| pdv-8 | 3 | ppsi | 22.07 µs | 97.48 µs | 111.06 µs | 112.11 µs | -14.47 µs |
| pdv-8 | 3 | ptp4l | 20.46 µs | 48.98 µs | 55.44 µs | 56.86 µs | -15.29 µs |
| pdv-8 | 3 | ptp4l-linreg | 20.39 µs | 74.33 µs | 92.24 µs | 92.79 µs | -10.84 µs |
| pdv-8 | 3 | ptp4l-twin | 13.74 µs | 33.15 µs | 36.41 µs | 37.42 µs | -12.56 µs |
| pdv-8 | 3 | ptpd | 330.03 µs | 1.34 ms | 1.38 ms | 1.38 ms | -443.27 µs |
| pdv-8 | 3 | statime | 7.43 µs | 13.99 µs | 14.07 µs | 14.08 µs | 0.10 µs |
| pdv-8 | 4 | anyway | 4.87 µs | 12.75 µs | 12.86 µs | 12.86 µs | 4.59 µs |
| pdv-8 | 4 | anyway-main | 25.22 µs | 59.74 µs | 60.49 µs | 60.49 µs | -28.24 µs |
| pdv-8 | 4 | anyway-swnoise2 | 2.63 µs | 9.41 µs | 9.52 µs | 9.52 µs | 2.94 µs |
| pdv-8 | 4 | ppsi | 35.95 µs | 105.82 µs | 108.96 µs | 109.09 µs | 37.65 µs |
| pdv-8 | 4 | ptp4l | 16.09 µs | 39.71 µs | 46.67 µs | 49.78 µs | -14.37 µs |
| pdv-8 | 4 | ptp4l-linreg | 25.13 µs | 96.08 µs | 105.93 µs | 106.88 µs | -13.94 µs |
| pdv-8 | 4 | ptp4l-twin | 10.49 µs | 50.61 µs | 61.86 µs | 63.89 µs | -2.05 µs |
| pdv-8 | 4 | ptpd | 526.40 µs | 1.99 ms | 2.04 ms | 2.04 ms | 692.65 µs |
| pdv-8 | 4 | statime | 5.14 µs | 10.95 µs | 11.76 µs | 11.95 µs | 5.63 µs |
| pdv-8 | 5 | anyway | 12.69 µs | 24.16 µs | 24.33 µs | 24.34 µs | 13.76 µs |
| pdv-8 | 5 | anyway-main | 30.47 µs | 257.48 µs | 258.29 µs | 258.31 µs | -45.70 µs |
| pdv-8 | 5 | anyway-swnoise2 | 6.31 µs | 12.00 µs | 12.18 µs | 12.18 µs | 5.31 µs |
| pdv-8 | 5 | ppsi | 31.40 µs | 97.13 µs | 101.35 µs | 101.60 µs | 34.69 µs |
| pdv-8 | 5 | ptp4l | 15.68 µs | 36.75 µs | 39.70 µs | 39.84 µs | -12.07 µs |
| pdv-8 | 5 | ptp4l-linreg | 15.62 µs | 78.09 µs | 94.34 µs | 95.58 µs | -9.06 µs |
| pdv-8 | 5 | ptp4l-twin | 14.00 µs | 43.52 µs | 51.18 µs | 54.03 µs | -14.19 µs |
| pdv-8 | 5 | ptpd | 343.07 µs | 1.27 ms | 1.30 ms | 1.30 ms | 447.52 µs |
| pdv-8 | 5 | statime | 3.19 µs | 7.39 µs | 7.97 µs | 7.98 µs | 2.03 µs |
| loss-8 | 1 | anyway | 2.93 µs | 14.18 µs | 15.10 µs | 15.10 µs | 1.30 µs |
| loss-8 | 1 | anyway-main | 16.69 µs | 21.25 µs | 21.49 µs | 21.51 µs | -15.74 µs |
| loss-8 | 1 | anyway-swnoise2 | 2.14 µs | 14.47 µs | 15.59 µs | 15.63 µs | -1.28 µs |
| loss-8 | 1 | ppsi | 10.80 µs | 25.05 µs | 26.03 µs | 26.09 µs | -9.66 µs |
| loss-8 | 1 | ptp4l | 8.46 µs | 14.34 µs | 15.13 µs | 15.21 µs | 8.72 µs |
| loss-8 | 1 | ptp4l-linreg | 6.20 µs | 15.13 µs | 18.87 µs | 19.89 µs | 5.72 µs |
| loss-8 | 1 | ptp4l-twin | 11.24 µs | 15.74 µs | 16.21 µs | 16.23 µs | 11.29 µs |
| loss-8 | 1 | ptpd | 19.29 µs | 52.17 µs | 71.94 µs | 74.69 µs | 2.75 µs |
| loss-8 | 1 | statime | 3.98 µs | 14.84 µs | 16.92 µs | 17.64 µs | 3.87 µs |
| loss-8 | 2 | anyway | 6.88 µs | 13.15 µs | 13.32 µs | 13.32 µs | 7.27 µs |
| loss-8 | 2 | anyway-main | 9.19 µs | 16.20 µs | 16.33 µs | 16.34 µs | -9.88 µs |
| loss-8 | 2 | anyway-swnoise2 | 1.98 µs | 9.36 µs | 9.60 µs | 9.61 µs | 0.06 µs |
| loss-8 | 2 | ppsi | 58.91 µs | 74.28 µs | 75.07 µs | 75.12 µs | 54.03 µs |
| loss-8 | 2 | ptp4l | 6.97 µs | 11.06 µs | 11.40 µs | 11.41 µs | 6.88 µs |
| loss-8 | 2 | ptp4l-linreg | 2.34 µs | 13.63 µs | 22.73 µs | 25.59 µs | 1.03 µs |
| loss-8 | 2 | ptp4l-twin | 1.58 µs | 5.12 µs | 5.71 µs | 5.79 µs | 0.15 µs |
| loss-8 | 2 | ptpd | 7.84 µs | 65.85 µs | 66.26 µs | 66.29 µs | 22.19 µs |
| loss-8 | 2 | statime | 4.18 µs | 6.55 µs | 6.59 µs | 6.59 µs | 4.19 µs |
| loss-8 | 3 | anyway | 7.01 µs | 9.70 µs | 9.77 µs | 9.77 µs | 6.59 µs |
| loss-8 | 3 | anyway-main | 27.87 µs | 31.84 µs | 32.04 µs | 32.05 µs | -26.27 µs |
| loss-8 | 3 | anyway-swnoise2 | 8.44 µs | 12.32 µs | 12.34 µs | 12.34 µs | 8.62 µs |
| loss-8 | 3 | ppsi | 143.89 µs | 240.89 µs | 241.08 µs | 241.09 µs | 158.12 µs |
| loss-8 | 3 | ptp4l | 5.45 µs | 9.05 µs | 9.36 µs | 9.43 µs | 5.32 µs |
| loss-8 | 3 | ptp4l-linreg | 2.24 µs | 10.73 µs | 13.21 µs | 13.33 µs | 0.75 µs |
| loss-8 | 3 | ptp4l-twin | 9.87 µs | 14.16 µs | 14.65 µs | 14.68 µs | 9.81 µs |
| loss-8 | 3 | ptpd | 148.36 µs | 235.48 µs | 244.68 µs | 245.37 µs | 145.27 µs |
| loss-8 | 3 | statime | 3.36 µs | 102.13 µs | 143.78 µs | 146.39 µs | 5.93 µs |
| loss-8 | 4 | anyway | 8.34 µs | 13.73 µs | 13.83 µs | 13.85 µs | 8.03 µs |
| loss-8 | 4 | anyway-main | 31.19 µs | 37.19 µs | 37.41 µs | 37.42 µs | -31.33 µs |
| loss-8 | 4 | anyway-swnoise2 | 2.28 µs | 12.92 µs | 14.76 µs | 14.93 µs | 1.55 µs |
| loss-8 | 4 | ppsi | 10.81 µs | 17.89 µs | 18.06 µs | 18.08 µs | 10.13 µs |
| loss-8 | 4 | ptp4l | 4.53 µs | 7.89 µs | 8.36 µs | 8.38 µs | 4.44 µs |
| loss-8 | 4 | ptp4l-linreg | 5.75 µs | 12.89 µs | 15.42 µs | 15.78 µs | 5.44 µs |
| loss-8 | 4 | ptp4l-twin | 8.65 µs | 12.04 µs | 12.48 µs | 12.50 µs | 8.68 µs |
| loss-8 | 4 | ptpd | 59.71 µs | 167.47 µs | 170.95 µs | 171.28 µs | 53.06 µs |
| loss-8 | 4 | statime | 7.32 µs | 9.62 µs | 9.68 µs | 9.68 µs | 7.13 µs |
| loss-8 | 5 | anyway | 4.94 µs | 8.13 µs | 8.29 µs | 8.31 µs | 4.53 µs |
| loss-8 | 5 | anyway-main | 16.44 µs | 18.32 µs | 18.40 µs | 18.40 µs | -15.97 µs |
| loss-8 | 5 | anyway-swnoise2 | 3.90 µs | 7.55 µs | 7.70 µs | 7.70 µs | 2.38 µs |
| loss-8 | 5 | ppsi | 34.19 µs | 53.80 µs | 54.06 µs | 54.06 µs | 33.23 µs |
| loss-8 | 5 | ptp4l | 2.88 µs | 6.99 µs | 7.83 µs | 7.95 µs | 2.95 µs |
| loss-8 | 5 | ptp4l-linreg | 9.28 µs | 14.96 µs | 16.94 µs | 18.21 µs | 8.96 µs |
| loss-8 | 5 | ptp4l-twin | 12.20 µs | 14.42 µs | 14.76 µs | 14.79 µs | 11.80 µs |
| loss-8 | 5 | ptpd | 233.36 µs | 676.90 µs | 688.96 µs | 689.84 µs | -280.26 µs |
| loss-8 | 5 | statime | 8.41 µs | 10.78 µs | 10.81 µs | 10.81 µs | 8.37 µs |
| asym-8 | 1 | anyway | 5.03 µs | 8.91 µs | 9.02 µs | 9.03 µs | -4.70 µs |
| asym-8 | 1 | anyway-main | 11.41 µs | 112.23 µs | 114.80 µs | 114.98 µs | -25.36 µs |
| asym-8 | 1 | anyway-swnoise2 | 2.77 µs | 16.80 µs | 17.30 µs | 17.32 µs | -2.74 µs |
| asym-8 | 1 | ppsi | 13.34 µs | 42.49 µs | 44.20 µs | 44.21 µs | 16.21 µs |
| asym-8 | 1 | ptp4l | 10.01 µs | 17.06 µs | 18.01 µs | 18.26 µs | -10.04 µs |
| asym-8 | 1 | ptp4l-linreg | 7.29 µs | 26.11 µs | 39.67 µs | 42.49 µs | -7.15 µs |
| asym-8 | 1 | ptp4l-twin | 7.74 µs | 11.40 µs | 11.64 µs | 11.67 µs | 7.71 µs |
| asym-8 | 1 | ptpd | 97.99 µs | 519.15 µs | 534.62 µs | 535.90 µs | -154.52 µs |
| asym-8 | 1 | statime | 4.85 µs | 9.60 µs | 9.90 µs | 9.91 µs | -4.27 µs |
| asym-8 | 2 | anyway | 1.75 µs | 5.30 µs | 5.40 µs | 5.40 µs | -1.44 µs |
| asym-8 | 2 | anyway-main | 12.49 µs | 110.28 µs | 113.67 µs | 113.77 µs | -23.13 µs |
| asym-8 | 2 | anyway-swnoise2 | 5.31 µs | 7.65 µs | 7.79 µs | 7.80 µs | 5.00 µs |
| asym-8 | 2 | ppsi | 13.13 µs | 55.54 µs | 57.97 µs | 58.13 µs | 19.26 µs |
| asym-8 | 2 | ptp4l | 3.59 µs | 10.47 µs | 11.10 µs | 11.23 µs | -3.79 µs |
| asym-8 | 2 | ptp4l-linreg | 10.91 µs | 28.99 µs | 39.51 µs | 41.76 µs | -10.85 µs |
| asym-8 | 2 | ptp4l-twin | 1.75 µs | 6.08 µs | 6.57 µs | 6.69 µs | 0.95 µs |
| asym-8 | 2 | ptpd | 82.46 µs | 378.32 µs | 385.60 µs | 386.37 µs | -119.87 µs |
| asym-8 | 2 | statime | 1.97 µs | 7.04 µs | 7.15 µs | 7.16 µs | -1.52 µs |
| asym-8 | 3 | anyway | 1.14 µs | 6.78 µs | 7.20 µs | 7.22 µs | -0.13 µs |
| asym-8 | 3 | anyway-main | 7.38 µs | 214.00 µs | 220.02 µs | 220.34 µs | -17.86 µs |
| asym-8 | 3 | anyway-swnoise2 | 4.66 µs | 8.20 µs | 8.31 µs | 8.31 µs | -4.62 µs |
| asym-8 | 3 | ppsi | 27.48 µs | 79.58 µs | 82.39 µs | 82.51 µs | 33.50 µs |
| asym-8 | 3 | ptp4l | 5.21 µs | 24.15 µs | 34.63 µs | 35.37 µs | -5.58 µs |
| asym-8 | 3 | ptp4l-linreg | 12.57 µs | 58.75 µs | 92.77 µs | 93.16 µs | -14.19 µs |
| asym-8 | 3 | ptp4l-twin | 7.53 µs | 24.65 µs | 36.54 µs | 37.54 µs | -7.86 µs |
| asym-8 | 3 | ptpd | 363.53 µs | 1.89 ms | 1.94 ms | 1.95 ms | 561.99 µs |
| asym-8 | 3 | statime | 2.96 µs | 53.42 µs | 217.50 µs | 1.68 ms | 0.44 µs |
| asym-8 | 4 | anyway | 7.19 µs | 10.06 µs | 10.13 µs | 10.14 µs | 7.27 µs |
| asym-8 | 4 | anyway-main | 7.27 µs | 125.22 µs | 126.63 µs | 126.73 µs | -18.41 µs |
| asym-8 | 4 | anyway-swnoise2 | 1.22 µs | 12.69 µs | 12.88 µs | 12.89 µs | -1.55 µs |
| asym-8 | 4 | ppsi | 15.13 µs | 105.52 µs | 107.09 µs | 107.16 µs | 31.66 µs |
| asym-8 | 4 | ptp4l | 10.84 µs | 24.22 µs | 25.77 µs | 25.99 µs | -11.18 µs |
| asym-8 | 4 | ptp4l-linreg | 11.70 µs | 37.08 µs | 44.06 µs | 44.90 µs | -12.08 µs |
| asym-8 | 4 | ptp4l-twin | 1.87 µs | 7.53 µs | 8.01 µs | 8.02 µs | -2.12 µs |
| asym-8 | 4 | ptpd | 94.14 µs | 498.50 µs | 513.75 µs | 514.79 µs | 148.75 µs |
| asym-8 | 4 | statime | 6.38 µs | 10.43 µs | 10.62 µs | 10.63 µs | -6.43 µs |
| asym-8 | 5 | anyway | 3.27 µs | 12.72 µs | 12.98 µs | 12.99 µs | -2.82 µs |
| asym-8 | 5 | anyway-main | 20.66 µs | 96.19 µs | 96.56 µs | 96.58 µs | -31.34 µs |
| asym-8 | 5 | anyway-swnoise2 | 1.27 µs | 4.53 µs | 4.60 µs | 4.61 µs | -1.23 µs |
| asym-8 | 5 | ppsi | 16.51 µs | 65.12 µs | 65.72 µs | 65.73 µs | 21.65 µs |
| asym-8 | 5 | ptp4l | 2.20 µs | 6.84 µs | 7.52 µs | 7.64 µs | -1.44 µs |
| asym-8 | 5 | ptp4l-linreg | 4.18 µs | 17.46 µs | 25.40 µs | 25.75 µs | -3.14 µs |
| asym-8 | 5 | ptp4l-twin | 9.41 µs | 14.06 µs | 14.77 µs | 14.93 µs | -9.07 µs |
| asym-8 | 5 | ptpd | 209.21 µs | 1.09 ms | 1.12 ms | 1.13 ms | 321.17 µs |
| asym-8 | 5 | statime | 8.95 µs | 11.48 µs | 11.56 µs | 11.56 µs | 8.96 µs |
| load-8 | 1 | anyway | 10.26 µs | 17.92 µs | 18.03 µs | 18.04 µs | 10.02 µs |
| load-8 | 1 | anyway-main | 181.21 µs | 229.26 µs | 235.66 µs | 235.93 µs | -173.77 µs |
| load-8 | 1 | anyway-swnoise2 | 2.69 µs | 6.83 µs | 7.88 µs | 8.04 µs | 0.96 µs |
| load-8 | 1 | ppsi | 86.39 µs | 481.76 µs | 602.74 µs | 619.34 µs | -47.07 µs |
| load-8 | 1 | ptp4l | 228.71 µs | 439.83 µs | 547.57 µs | 561.01 µs | -209.18 µs |
| load-8 | 1 | ptp4l-linreg | 245.99 µs | 766.19 µs | 856.03 µs | 864.66 µs | -167.27 µs |
| load-8 | 1 | ptp4l-twin | 195.12 µs | 480.09 µs | 563.98 µs | 580.11 µs | -193.74 µs |
| load-8 | 1 | ptpd | 212.46 µs | 1.38 ms | 1.40 ms | 1.40 ms | 409.63 µs |
| load-8 | 1 | statime | 177.56 µs | 2.98 ms | 4.30 ms | 4.92 ms | -345.62 µs |
| load-8 | 2 | anyway | 7.18 µs | 10.42 µs | 10.46 µs | 10.46 µs | 6.56 µs |
| load-8 | 2 | anyway-main | 189.97 µs | 236.71 µs | 237.35 µs | 237.36 µs | -186.34 µs |
| load-8 | 2 | anyway-swnoise2 | 6.66 µs | 15.83 µs | 15.88 µs | 15.88 µs | 6.51 µs |
| load-8 | 2 | ppsi | 111.29 µs | 1.21 ms | 1.42 ms | 1.42 ms | -160.10 µs |
| load-8 | 2 | ptp4l | 134.66 µs | 492.20 µs | 565.96 µs | 576.25 µs | -100.61 µs |
| load-8 | 2 | ptp4l-linreg | 276.58 µs | 823.38 µs | 1.09 ms | 1.32 ms | -171.94 µs |
| load-8 | 2 | ptp4l-twin | 212.67 µs | 569.87 µs | 637.78 µs | 651.82 µs | -99.26 µs |
| load-8 | 2 | ptpd | 383.86 µs | 1.73 ms | 1.78 ms | 1.79 ms | -518.19 µs |
| load-8 | 2 | statime | 170.33 µs | 3.28 ms | 4.73 ms | 5.11 ms | -374.49 µs |
| load-8 | 3 | anyway | 10.19 µs | 29.27 µs | 31.92 µs | 32.17 µs | 9.97 µs |
| load-8 | 3 | anyway-main | 186.13 µs | 223.88 µs | 225.18 µs | 225.20 µs | -182.21 µs |
| load-8 | 3 | anyway-swnoise2 | 11.02 µs | 16.35 µs | 16.49 µs | 16.49 µs | 10.71 µs |
| load-8 | 3 | ppsi | 119.77 µs | 615.41 µs | 756.78 µs | 773.99 µs | -140.63 µs |
| load-8 | 3 | ptp4l | 192.92 µs | 556.73 µs | 630.06 µs | 645.54 µs | -163.47 µs |
| load-8 | 3 | ptp4l-linreg | 275.49 µs | 748.68 µs | 828.69 µs | 835.41 µs | -183.00 µs |
| load-8 | 3 | ptp4l-twin | 236.43 µs | 486.52 µs | 549.14 µs | 567.12 µs | -194.64 µs |
| load-8 | 3 | ptpd | 313.69 µs | 1.52 ms | 1.58 ms | 1.59 ms | -490.28 µs |
| load-8 | 3 | statime | 163.53 µs | 3.01 ms | 4.49 ms | 6.33 ms | -388.48 µs |
| load-8 | 4 | anyway | 8.91 µs | 21.66 µs | 22.04 µs | 22.05 µs | 9.38 µs |
| load-8 | 4 | anyway-main | 186.38 µs | 233.71 µs | 234.13 µs | 234.15 µs | -190.15 µs |
| load-8 | 4 | anyway-swnoise2 | 3.27 µs | 14.08 µs | 14.45 µs | 14.45 µs | 2.50 µs |
| load-8 | 4 | ppsi | 116.36 µs | 480.79 µs | 536.89 µs | 540.74 µs | -125.99 µs |
| load-8 | 4 | ptp4l | 180.80 µs | 494.67 µs | 541.83 µs | 551.86 µs | -164.86 µs |
| load-8 | 4 | ptp4l-linreg | 205.75 µs | 668.37 µs | 924.50 µs | 939.35 µs | -168.95 µs |
| load-8 | 4 | ptp4l-twin | 160.29 µs | 395.61 µs | 458.46 µs | 462.80 µs | -133.55 µs |
| load-8 | 4 | ptpd | 69.11 µs | 268.33 µs | 292.01 µs | 293.70 µs | 71.66 µs |
| load-8 | 4 | statime | 130.78 µs | 3.05 ms | 5.22 ms | 7.70 ms | -356.45 µs |
| load-8 | 5 | anyway | 9.54 µs | 29.17 µs | 31.29 µs | 31.34 µs | 9.28 µs |
| load-8 | 5 | anyway-main | 177.13 µs | 243.56 µs | 244.31 µs | 244.36 µs | -178.06 µs |
| load-8 | 5 | anyway-swnoise2 | 5.16 µs | 11.15 µs | 11.53 µs | 11.54 µs | 4.30 µs |
| load-8 | 5 | ppsi | 106.85 µs | 522.44 µs | 565.53 µs | 567.58 µs | -132.29 µs |
| load-8 | 5 | ptp4l | 198.20 µs | 401.28 µs | 448.62 µs | 461.42 µs | -198.26 µs |
| load-8 | 5 | ptp4l-linreg | 205.34 µs | 634.86 µs | 740.78 µs | 900.84 µs | -146.05 µs |
| load-8 | 5 | ptp4l-twin | 170.75 µs | 459.10 µs | 502.38 µs | 510.44 µs | -54.78 µs |
| load-8 | 5 | ptpd | 187.36 µs | 868.55 µs | 883.53 µs | 884.14 µs | 280.48 µs |
| load-8 | 5 | statime | 145.24 µs | 2.70 ms | 4.35 ms | 4.95 ms | -320.65 µs |
| lead-anyway | 1 | anyway | 5.37 µs | 9.46 µs | 9.49 µs | 9.49 µs | 5.35 µs |
| lead-anyway | 1 | anyway-main | 12.60 µs | 15.55 µs | 15.71 µs | 15.73 µs | -12.06 µs |
| lead-anyway | 1 | anyway-swnoise2 | 4.39 µs | 8.70 µs | 9.03 µs | 9.06 µs | 4.16 µs |
| lead-anyway | 1 | ppsi | 68.22 µs | 379.29 µs | 390.05 µs | 390.61 µs | -110.34 µs |
| lead-anyway | 1 | ptp4l | 10.48 µs | 12.86 µs | 13.15 µs | 13.16 µs | 10.28 µs |
| lead-anyway | 1 | ptp4l-linreg | 2.58 µs | 11.12 µs | 15.57 µs | 17.55 µs | 2.04 µs |
| lead-anyway | 1 | ptp4l-twin | 9.58 µs | 13.29 µs | 13.63 µs | 13.65 µs | 9.55 µs |
| lead-anyway | 1 | ptpd | 28.92 µs | 119.53 µs | 123.03 µs | 123.31 µs | 39.33 µs |
| lead-anyway | 1 | statime | 2.01 µs | 7.33 µs | 7.60 µs | 7.61 µs | 2.25 µs |
| lead-anyway | 2 | anyway | 2.67 µs | 10.83 µs | 11.08 µs | 11.09 µs | -0.72 µs |
| lead-anyway | 2 | anyway-main | 12.46 µs | 18.47 µs | 18.51 µs | 18.51 µs | -13.09 µs |
| lead-anyway | 2 | anyway-swnoise2 | 2.35 µs | 7.39 µs | 7.60 µs | 7.61 µs | -0.56 µs |
| lead-anyway | 2 | ppsi | 79.94 µs | 529.69 µs | 548.02 µs | 549.60 µs | -138.82 µs |
| lead-anyway | 2 | ptp4l | 2.87 µs | 6.11 µs | 6.51 µs | 6.61 µs | 2.90 µs |
| lead-anyway | 2 | ptp4l-linreg | 7.16 µs | 11.36 µs | 11.95 µs | 12.07 µs | 7.10 µs |
| lead-anyway | 2 | ptp4l-twin | 5.66 µs | 8.52 µs | 8.91 µs | 8.95 µs | 5.64 µs |
| lead-anyway | 2 | ptpd | 11.45 µs | 56.36 µs | 58.07 µs | 58.22 µs | 19.28 µs |
| lead-anyway | 2 | statime | 2.35 µs | 5.82 µs | 6.01 µs | 6.01 µs | 1.59 µs |
| lead-anyway | 3 | anyway | 1.34 µs | 5.91 µs | 6.09 µs | 6.10 µs | -0.45 µs |
| lead-anyway | 3 | anyway-main | 9.20 µs | 11.24 µs | 11.38 µs | 11.38 µs | -8.88 µs |
| lead-anyway | 3 | anyway-swnoise2 | 2.63 µs | 5.69 µs | 5.77 µs | 5.77 µs | 2.76 µs |
| lead-anyway | 3 | ppsi | 132.31 µs | 620.01 µs | 636.34 µs | 637.59 µs | -189.91 µs |
| lead-anyway | 3 | ptp4l | 1.79 µs | 4.20 µs | 4.84 µs | 4.89 µs | 1.35 µs |
| lead-anyway | 3 | ptp4l-linreg | 3.50 µs | 9.80 µs | 10.19 µs | 10.86 µs | 3.34 µs |
| lead-anyway | 3 | ptp4l-twin | 8.22 µs | 10.71 µs | 11.00 µs | 11.01 µs | 8.30 µs |
| lead-anyway | 3 | ptpd | 4.87 µs | 41.85 µs | 43.76 µs | 43.88 µs | -7.72 µs |
| lead-anyway | 3 | statime | 7.06 µs | 9.37 µs | 9.47 µs | 9.47 µs | 7.25 µs |
| lead-anyway | 4 | anyway | 7.53 µs | 13.01 µs | 13.27 µs | 13.28 µs | 7.60 µs |
| lead-anyway | 4 | anyway-main | 25.52 µs | 30.00 µs | 30.03 µs | 30.03 µs | -25.40 µs |
| lead-anyway | 4 | anyway-swnoise2 | 1.97 µs | 7.44 µs | 7.95 µs | 7.99 µs | 1.05 µs |
| lead-anyway | 4 | ppsi | 222.81 µs | 1.15 ms | 1.18 ms | 1.18 ms | 345.56 µs |
| lead-anyway | 4 | ptp4l | 10.29 µs | 12.04 µs | 12.26 µs | 12.27 µs | 10.12 µs |
| lead-anyway | 4 | ptp4l-linreg | 3.16 µs | 9.57 µs | 10.95 µs | 11.31 µs | 3.16 µs |
| lead-anyway | 4 | ptp4l-twin | 5.08 µs | 7.74 µs | 8.28 µs | 8.30 µs | 5.19 µs |
| lead-anyway | 4 | ptpd | 5.47 µs | 8.80 µs | 8.92 µs | 8.92 µs | 5.72 µs |
| lead-anyway | 4 | statime | 4.17 µs | 6.35 µs | 6.42 µs | 6.42 µs | 4.21 µs |
| lead-anyway | 5 | anyway | 7.00 µs | 10.55 µs | 10.64 µs | 10.64 µs | 7.08 µs |
| lead-anyway | 5 | anyway-main | 16.86 µs | 20.20 µs | 20.41 µs | 20.42 µs | -16.73 µs |
| lead-anyway | 5 | anyway-swnoise2 | 2.26 µs | 5.83 µs | 5.89 µs | 5.89 µs | 1.88 µs |
| lead-anyway | 5 | ppsi | 107.44 µs | 612.58 µs | 632.41 µs | 633.93 µs | 176.74 µs |
| lead-anyway | 5 | ptp4l | 1.36 µs | 4.69 µs | 4.87 µs | 4.92 µs | 1.09 µs |
| lead-anyway | 5 | ptp4l-linreg | 6.72 µs | 11.33 µs | 12.21 µs | 12.24 µs | 6.49 µs |
| lead-anyway | 5 | ptp4l-twin | 2.84 µs | 5.99 µs | 6.22 µs | 6.27 µs | 2.91 µs |
| lead-anyway | 5 | ptpd | 14.11 µs | 80.11 µs | 81.99 µs | 82.18 µs | -22.30 µs |
| lead-anyway | 5 | statime | 8.17 µs | 10.09 µs | 10.14 µs | 10.14 µs | 8.14 µs |
| lead-ptp4l | 1 | anyway | 1.53 µs | 4.99 µs | 5.08 µs | 5.09 µs | 0.98 µs |
| lead-ptp4l | 1 | anyway-main | 23.32 µs | 28.50 µs | 28.55 µs | 28.55 µs | -24.33 µs |
| lead-ptp4l | 1 | anyway-swnoise2 | 1.07 µs | 5.98 µs | 6.03 µs | 6.03 µs | -1.35 µs |
| lead-ptp4l | 1 | ppsi | 32.64 µs | 88.21 µs | 91.01 µs | 91.25 µs | 38.05 µs |
| lead-ptp4l | 1 | ptp4l | 5.73 µs | 8.84 µs | 9.11 µs | 9.12 µs | 5.84 µs |
| lead-ptp4l | 1 | ptp4l-linreg | 3.90 µs | 10.86 µs | 12.70 µs | 12.90 µs | 4.05 µs |
| lead-ptp4l | 1 | ptp4l-twin | 3.07 µs | 6.72 µs | 7.45 µs | 7.52 µs | 3.02 µs |
| lead-ptp4l | 1 | ptpd | 118.95 µs | 576.40 µs | 593.69 µs | 595.02 µs | 176.48 µs |
| lead-ptp4l | 1 | statime | 8.28 µs | 11.34 µs | 11.43 µs | 11.43 µs | 8.40 µs |
| lead-ptp4l | 2 | anyway | 3.09 µs | 9.43 µs | 10.01 µs | 10.03 µs | 2.00 µs |
| lead-ptp4l | 2 | anyway-main | 18.18 µs | 25.64 µs | 25.70 µs | 25.70 µs | -18.50 µs |
| lead-ptp4l | 2 | anyway-swnoise2 | 2.29 µs | 8.77 µs | 10.57 µs | 10.66 µs | -0.70 µs |
| lead-ptp4l | 2 | ppsi | 4.48 µs | 11.11 µs | 11.85 µs | 11.88 µs | 4.42 µs |
| lead-ptp4l | 2 | ptp4l | 2.77 µs | 6.96 µs | 7.48 µs | 7.53 µs | 2.64 µs |
| lead-ptp4l | 2 | ptp4l-linreg | 5.29 µs | 12.89 µs | 18.20 µs | 18.38 µs | 5.16 µs |
| lead-ptp4l | 2 | ptp4l-twin | 4.34 µs | 8.17 µs | 8.41 µs | 8.42 µs | 4.19 µs |
| lead-ptp4l | 2 | ptpd | 95.57 µs | 473.17 µs | 486.35 µs | 487.36 µs | 145.31 µs |
| lead-ptp4l | 2 | statime | 7.81 µs | 9.77 µs | 9.81 µs | 9.81 µs | 7.36 µs |
| lead-ptp4l | 3 | anyway | 2.20 µs | 11.81 µs | 12.40 µs | 12.42 µs | -0.31 µs |
| lead-ptp4l | 3 | anyway-main | 14.01 µs | 17.14 µs | 17.19 µs | 17.20 µs | -13.65 µs |
| lead-ptp4l | 3 | anyway-swnoise2 | 4.48 µs | 6.50 µs | 6.54 µs | 6.54 µs | 3.90 µs |
| lead-ptp4l | 3 | ppsi | 16.82 µs | 56.51 µs | 58.48 µs | 58.58 µs | 20.46 µs |
| lead-ptp4l | 3 | ptp4l | 6.42 µs | 8.78 µs | 9.04 µs | 9.05 µs | 6.34 µs |
| lead-ptp4l | 3 | ptp4l-linreg | 2.21 µs | 8.67 µs | 11.36 µs | 12.14 µs | 1.85 µs |
| lead-ptp4l | 3 | ptp4l-twin | 2.79 µs | 6.42 µs | 6.64 µs | 6.71 µs | 2.66 µs |
| lead-ptp4l | 3 | ptpd | 76.74 µs | 370.15 µs | 381.28 µs | 382.12 µs | 115.42 µs |
| lead-ptp4l | 3 | statime | 3.65 µs | 6.59 µs | 6.63 µs | 6.63 µs | 3.82 µs |
| lead-ptp4l | 4 | anyway | 6.64 µs | 11.18 µs | 11.22 µs | 11.22 µs | 6.37 µs |
| lead-ptp4l | 4 | anyway-main | 22.34 µs | 27.50 µs | 27.81 µs | 27.82 µs | -21.22 µs |
| lead-ptp4l | 4 | anyway-swnoise2 | 2.09 µs | 11.71 µs | 12.06 µs | 12.07 µs | -1.34 µs |
| lead-ptp4l | 4 | ppsi | 5.81 µs | 29.25 µs | 29.37 µs | 29.39 µs | -1.30 µs |
| lead-ptp4l | 4 | ptp4l | 6.95 µs | 9.79 µs | 10.16 µs | 10.18 µs | 6.84 µs |
| lead-ptp4l | 4 | ptp4l-linreg | 5.65 µs | 11.44 µs | 14.37 µs | 18.17 µs | 5.28 µs |
| lead-ptp4l | 4 | ptp4l-twin | 1.30 µs | 5.32 µs | 6.24 µs | 6.27 µs | 1.14 µs |
| lead-ptp4l | 4 | ptpd | 72.22 µs | 390.83 µs | 401.98 µs | 402.83 µs | -112.03 µs |
| lead-ptp4l | 4 | statime | 3.33 µs | 9.89 µs | 9.96 µs | 9.96 µs | 3.77 µs |
| lead-ptp4l | 5 | anyway | 3.19 µs | 6.44 µs | 6.47 µs | 6.48 µs | 3.21 µs |
| lead-ptp4l | 5 | anyway-main | 27.41 µs | 31.56 µs | 31.61 µs | 31.62 µs | -27.34 µs |
| lead-ptp4l | 5 | anyway-swnoise2 | 2.80 µs | 5.69 µs | 5.79 µs | 5.80 µs | 2.39 µs |
| lead-ptp4l | 5 | ppsi | 5.79 µs | 56.02 µs | 59.32 µs | 59.34 µs | -12.11 µs |
| lead-ptp4l | 5 | ptp4l | 7.37 µs | 10.21 µs | 10.42 µs | 10.43 µs | 7.25 µs |
| lead-ptp4l | 5 | ptp4l-linreg | 6.09 µs | 12.52 µs | 13.96 µs | 14.26 µs | 5.93 µs |
| lead-ptp4l | 5 | ptp4l-twin | 8.52 µs | 11.00 µs | 11.52 µs | 11.57 µs | 8.45 µs |
| lead-ptp4l | 5 | ptpd | 150.52 µs | 758.42 µs | 781.02 µs | 782.83 µs | 228.49 µs |
| lead-ptp4l | 5 | statime | 1.66 µs | 5.56 µs | 5.68 µs | 5.68 µs | 1.85 µs |
| lead-ptpd | 1 | anyway | 7.19 µs | 9.57 µs | 9.61 µs | 9.61 µs | 6.84 µs |
| lead-ptpd | 1 | anyway-main | 11.44 µs | 15.13 µs | 15.18 µs | 15.18 µs | -11.84 µs |
| lead-ptpd | 1 | anyway-swnoise2 | 2.12 µs | 8.73 µs | 9.04 µs | 9.04 µs | 1.04 µs |
| lead-ptpd | 1 | ppsi | 196.07 µs | 1.10 ms | 1.13 ms | 1.13 ms | -312.39 µs |
| lead-ptpd | 1 | ptp4l | 1.91 µs | 5.69 µs | 6.15 µs | 6.19 µs | 1.85 µs |
| lead-ptpd | 1 | ptp4l-linreg | 5.09 µs | 11.40 µs | 13.64 µs | 14.20 µs | 4.66 µs |
| lead-ptpd | 1 | ptp4l-twin | 6.64 µs | 9.11 µs | 9.62 µs | 9.63 µs | 6.45 µs |
| lead-ptpd | 1 | ptpd | 212.39 µs | 1.15 ms | 1.18 ms | 1.18 ms | -335.35 µs |
| lead-ptpd | 1 | statime | 2.36 µs | 5.49 µs | 5.76 µs | 5.77 µs | 1.84 µs |
| lead-ptpd | 2 | anyway | 2.26 µs | 11.50 µs | 11.73 µs | 11.73 µs | 0.91 µs |
| lead-ptpd | 2 | anyway-main | 21.27 µs | 31.68 µs | 32.38 µs | 32.40 µs | -21.34 µs |
| lead-ptpd | 2 | anyway-swnoise2 | 3.18 µs | 9.54 µs | 9.67 µs | 9.68 µs | 3.11 µs |
| lead-ptpd | 2 | ppsi | 96.27 µs | 402.99 µs | 411.12 µs | 411.80 µs | 132.92 µs |
| lead-ptpd | 2 | ptp4l | 3.53 µs | 8.23 µs | 8.86 µs | 8.92 µs | 3.69 µs |
| lead-ptpd | 2 | ptp4l-linreg | 2.62 µs | 9.50 µs | 11.51 µs | 12.66 µs | 1.68 µs |
| lead-ptpd | 2 | ptp4l-twin | 4.42 µs | 9.16 µs | 9.40 µs | 9.43 µs | 4.54 µs |
| lead-ptpd | 2 | ptpd | 74.13 µs | 375.76 µs | 385.74 µs | 386.55 µs | 114.28 µs |
| lead-ptpd | 2 | statime | 7.79 µs | 10.38 µs | 10.50 µs | 10.50 µs | 8.05 µs |
| lead-ptpd | 3 | anyway | 3.09 µs | 9.79 µs | 9.98 µs | 9.99 µs | 1.82 µs |
| lead-ptpd | 3 | anyway-main | 20.13 µs | 25.15 µs | 25.25 µs | 25.26 µs | -19.87 µs |
| lead-ptpd | 3 | anyway-swnoise2 | 2.21 µs | 11.51 µs | 12.48 µs | 12.54 µs | 0.21 µs |
| lead-ptpd | 3 | ppsi | 101.92 µs | 528.84 µs | 543.61 µs | 544.82 µs | -150.85 µs |
| lead-ptpd | 3 | ptp4l | 6.53 µs | 9.43 µs | 9.68 µs | 9.79 µs | 6.40 µs |
| lead-ptpd | 3 | ptp4l-linreg | 5.44 µs | 9.84 µs | 10.12 µs | 10.17 µs | 5.37 µs |
| lead-ptpd | 3 | ptp4l-twin | 1.25 µs | 4.10 µs | 4.37 µs | 4.57 µs | 0.90 µs |
| lead-ptpd | 3 | ptpd | 90.73 µs | 503.51 µs | 518.89 µs | 520.05 µs | -144.81 µs |
| lead-ptpd | 3 | statime | 3.24 µs | 7.28 µs | 7.37 µs | 7.38 µs | 3.37 µs |
| lead-ptpd | 4 | anyway | 5.25 µs | 9.62 µs | 9.67 µs | 9.67 µs | 5.42 µs |
| lead-ptpd | 4 | anyway-main | 24.41 µs | 27.90 µs | 28.10 µs | 28.11 µs | -23.31 µs |
| lead-ptpd | 4 | anyway-swnoise2 | 3.12 µs | 10.84 µs | 11.17 µs | 11.19 µs | 1.44 µs |
| lead-ptpd | 4 | ppsi | 206.43 µs | 1.16 ms | 1.19 ms | 1.19 ms | -333.96 µs |
| lead-ptpd | 4 | ptp4l | 1.70 µs | 6.90 µs | 7.34 µs | 7.36 µs | 1.21 µs |
| lead-ptpd | 4 | ptp4l-linreg | 6.41 µs | 12.48 µs | 13.47 µs | 13.50 µs | 6.62 µs |
| lead-ptpd | 4 | ptp4l-twin | 5.36 µs | 9.39 µs | 9.72 µs | 9.75 µs | 5.64 µs |
| lead-ptpd | 4 | ptpd | 251.28 µs | 1.31 ms | 1.34 ms | 1.35 ms | -387.32 µs |
| lead-ptpd | 4 | statime | 9.68 µs | 12.22 µs | 12.34 µs | 12.34 µs | 9.75 µs |
| lead-ptpd | 5 | anyway | 2.98 µs | 14.85 µs | 17.73 µs | 17.87 µs | 1.30 µs |
| lead-ptpd | 5 | anyway-main | 26.14 µs | 30.94 µs | 31.03 µs | 31.04 µs | -25.75 µs |
| lead-ptpd | 5 | anyway-swnoise2 | 6.30 µs | 10.11 µs | 10.32 µs | 10.33 µs | 5.72 µs |
| lead-ptpd | 5 | ppsi | 348.10 µs | 1.58 ms | 1.63 ms | 1.63 ms | 489.12 µs |
| lead-ptpd | 5 | ptp4l | 1.49 µs | 4.72 µs | 5.55 µs | 5.62 µs | 1.17 µs |
| lead-ptpd | 5 | ptp4l-linreg | 6.05 µs | 11.13 µs | 12.68 µs | 13.39 µs | 5.92 µs |
| lead-ptpd | 5 | ptp4l-twin | 7.02 µs | 8.92 µs | 9.09 µs | 9.11 µs | 6.85 µs |
| lead-ptpd | 5 | ptpd | 319.95 µs | 1.66 ms | 1.71 ms | 1.72 ms | 494.81 µs |
| lead-ptpd | 5 | statime | 4.25 µs | 8.21 µs | 8.32 µs | 8.32 µs | 4.68 µs |
| lead-statime | 1 | anyway | 5.71 µs | 10.14 µs | 10.17 µs | 10.17 µs | 6.06 µs |
| lead-statime | 1 | anyway-main | 25.60 µs | 30.59 µs | 30.61 µs | 30.61 µs | -25.93 µs |
| lead-statime | 1 | anyway-swnoise2 | 3.02 µs | 7.52 µs | 7.66 µs | 7.66 µs | 2.78 µs |
| lead-statime | 1 | ppsi | 9.69 µs | 94.39 µs | 97.01 µs | 97.19 µs | -24.41 µs |
| lead-statime | 1 | ptp4l | 2.73 µs | 6.21 µs | 6.46 µs | 6.49 µs | 2.80 µs |
| lead-statime | 1 | ptp4l-linreg | 1.52 µs | 8.97 µs | 10.68 µs | 10.74 µs | 0.24 µs |
| lead-statime | 1 | ptp4l-twin | 3.84 µs | 7.92 µs | 8.14 µs | 8.15 µs | 3.96 µs |
| lead-statime | 1 | ptpd | 6.02 µs | 9.61 µs | 9.84 µs | 9.85 µs | 6.16 µs |
| lead-statime | 1 | statime | 8.26 µs | 10.46 µs | 10.54 µs | 10.54 µs | 8.03 µs |
| lead-statime | 2 | anyway | 1.72 µs | 13.92 µs | 14.57 µs | 14.69 µs | -0.30 µs |
| lead-statime | 2 | anyway-main | 14.47 µs | 20.87 µs | 20.96 µs | 20.97 µs | -14.37 µs |
| lead-statime | 2 | anyway-swnoise2 | 2.58 µs | 17.92 µs | 19.26 µs | 19.33 µs | -1.76 µs |
| lead-statime | 2 | ppsi | 9.06 µs | 23.08 µs | 23.89 µs | 24.03 µs | 10.77 µs |
| lead-statime | 2 | ptp4l | 4.64 µs | 7.66 µs | 7.78 µs | 7.79 µs | 4.73 µs |
| lead-statime | 2 | ptp4l-linreg | 6.09 µs | 11.29 µs | 12.24 µs | 12.25 µs | 5.91 µs |
| lead-statime | 2 | ptp4l-twin | 1.06 µs | 5.15 µs | 5.55 µs | 5.59 µs | 0.31 µs |
| lead-statime | 2 | ptpd | 3.23 µs | 9.28 µs | 9.38 µs | 9.39 µs | 3.21 µs |
| lead-statime | 2 | statime | 8.16 µs | 11.27 µs | 11.32 µs | 11.32 µs | 8.23 µs |
| lead-statime | 3 | anyway | 1.92 µs | 10.21 µs | 10.41 µs | 10.41 µs | -2.05 µs |
| lead-statime | 3 | anyway-main | 22.93 µs | 26.33 µs | 26.41 µs | 26.41 µs | -22.90 µs |
| lead-statime | 3 | anyway-swnoise2 | 5.84 µs | 8.64 µs | 8.66 µs | 8.67 µs | 5.96 µs |
| lead-statime | 3 | ppsi | 3.84 µs | 22.72 µs | 24.48 µs | 24.67 µs | -3.16 µs |
| lead-statime | 3 | ptp4l | 5.22 µs | 8.74 µs | 8.90 µs | 8.91 µs | 5.11 µs |
| lead-statime | 3 | ptp4l-linreg | 4.78 µs | 9.05 µs | 9.68 µs | 9.70 µs | 4.50 µs |
| lead-statime | 3 | ptp4l-twin | 2.22 µs | 6.23 µs | 6.47 µs | 6.48 µs | 2.31 µs |
| lead-statime | 3 | ptpd | 5.69 µs | 7.00 µs | 7.19 µs | 7.22 µs | 5.58 µs |
| lead-statime | 3 | statime | 2.70 µs | 3.95 µs | 4.04 µs | 4.05 µs | 2.71 µs |
| lead-statime | 4 | anyway | 4.36 µs | 9.60 µs | 9.86 µs | 9.87 µs | 3.83 µs |
| lead-statime | 4 | anyway-main | 22.30 µs | 26.09 µs | 26.11 µs | 26.12 µs | -22.04 µs |
| lead-statime | 4 | anyway-swnoise2 | 4.83 µs | 10.03 µs | 10.21 µs | 10.22 µs | 4.55 µs |
| lead-statime | 4 | ppsi | 4.05 µs | 32.54 µs | 33.02 µs | 33.15 µs | -4.58 µs |
| lead-statime | 4 | ptp4l | 1.62 µs | 4.00 µs | 4.16 µs | 4.20 µs | 1.39 µs |
| lead-statime | 4 | ptp4l-linreg | 2.23 µs | 9.89 µs | 12.76 µs | 13.01 µs | -0.38 µs |
| lead-statime | 4 | ptp4l-twin | 3.97 µs | 8.08 µs | 8.23 µs | 8.28 µs | 3.72 µs |
| lead-statime | 4 | ptpd | 4.30 µs | 11.17 µs | 11.35 µs | 11.38 µs | 4.70 µs |
| lead-statime | 4 | statime | 8.89 µs | 12.71 µs | 12.76 µs | 12.76 µs | 9.13 µs |
| lead-statime | 5 | anyway | 3.61 µs | 7.03 µs | 7.14 µs | 7.14 µs | 3.46 µs |
| lead-statime | 5 | anyway-main | 12.85 µs | 16.82 µs | 16.85 µs | 16.85 µs | -12.99 µs |
| lead-statime | 5 | anyway-swnoise2 | 2.09 µs | 8.36 µs | 8.53 µs | 8.53 µs | -1.31 µs |
| lead-statime | 5 | ppsi | 6.28 µs | 61.78 µs | 64.37 µs | 64.59 µs | -12.75 µs |
| lead-statime | 5 | ptp4l | 2.88 µs | 5.91 µs | 6.21 µs | 6.24 µs | 2.75 µs |
| lead-statime | 5 | ptp4l-linreg | 1.85 µs | 10.50 µs | 13.00 µs | 13.14 µs | 0.76 µs |
| lead-statime | 5 | ptp4l-twin | 5.50 µs | 7.77 µs | 7.91 µs | 7.93 µs | 5.44 µs |
| lead-statime | 5 | ptpd | 4.20 µs | 8.34 µs | 8.47 µs | 8.52 µs | 4.13 µs |
| lead-statime | 5 | statime | 9.05 µs | 11.46 µs | 11.67 µs | 11.67 µs | 9.09 µs |
| lead-ppsi | 1 | anyway | 2.69 µs | 6.17 µs | 6.26 µs | 6.27 µs | 0.38 µs |
| lead-ppsi | 1 | anyway-main | 37.08 µs | 47.12 µs | 47.19 µs | 47.19 µs | -38.18 µs |
| lead-ppsi | 1 | anyway-swnoise2 | 3.66 µs | 14.15 µs | 14.40 µs | 14.41 µs | -3.62 µs |
| lead-ppsi | 1 | ppsi | 223.30 µs | 1.16 ms | 1.19 ms | 1.19 ms | -349.93 µs |
| lead-ppsi | 1 | ptp4l | 5.04 µs | 10.59 µs | 14.96 µs | 15.13 µs | -5.01 µs |
| lead-ppsi | 1 | ptp4l-linreg | 4.58 µs | 16.83 µs | 26.18 µs | 29.47 µs | -4.12 µs |
| lead-ppsi | 1 | ptp4l-twin | 2.40 µs | 6.51 µs | 6.87 µs | 6.89 µs | 2.18 µs |
| lead-ppsi | 1 | ptpd | 6.24 µs | 39.39 µs | 41.33 µs | 41.37 µs | -10.81 µs |
| lead-ppsi | 1 | statime | 2.19 µs | 8.15 µs | 8.38 µs | 8.38 µs | -1.10 µs |
| lead-ppsi | 2 | anyway | 3.20 µs | 11.90 µs | 12.12 µs | 12.13 µs | -1.57 µs |
| lead-ppsi | 2 | anyway-main | 24.59 µs | 36.04 µs | 36.24 µs | 36.24 µs | -24.30 µs |
| lead-ppsi | 2 | anyway-swnoise2 | 2.72 µs | 12.43 µs | 12.84 µs | 12.85 µs | -1.79 µs |
| lead-ppsi | 2 | ppsi | 388.54 µs | 1.91 ms | 1.96 ms | 1.96 ms | -607.09 µs |
| lead-ppsi | 2 | ptp4l | 4.79 µs | 10.86 µs | 11.30 µs | 11.30 µs | -5.12 µs |
| lead-ppsi | 2 | ptp4l-linreg | 3.80 µs | 17.39 µs | 22.31 µs | 22.44 µs | -3.29 µs |
| lead-ppsi | 2 | ptp4l-twin | 1.46 µs | 4.88 µs | 5.50 µs | 5.55 µs | -0.10 µs |
| lead-ppsi | 2 | ptpd | 36.63 µs | 172.63 µs | 176.09 µs | 176.34 µs | 52.30 µs |
| lead-ppsi | 2 | statime | 4.85 µs | 9.80 µs | 9.82 µs | 9.82 µs | 4.58 µs |
| lead-ppsi | 3 | anyway | 1.49 µs | 9.25 µs | 9.51 µs | 9.52 µs | 0.73 µs |
| lead-ppsi | 3 | anyway-main | 16.94 µs | 21.56 µs | 21.64 µs | 21.65 µs | -16.82 µs |
| lead-ppsi | 3 | anyway-swnoise2 | 4.75 µs | 9.35 µs | 9.49 µs | 9.51 µs | -4.20 µs |
| lead-ppsi | 3 | ppsi | 581.70 µs | 2.92 ms | 2.98 ms | 2.99 ms | -902.90 µs |
| lead-ppsi | 3 | ptp4l | 1.74 µs | 5.04 µs | 5.68 µs | 5.72 µs | 1.21 µs |
| lead-ppsi | 3 | ptp4l-linreg | 5.17 µs | 16.40 µs | 19.44 µs | 21.58 µs | -4.81 µs |
| lead-ppsi | 3 | ptp4l-twin | 3.44 µs | 8.08 µs | 8.78 µs | 8.82 µs | -3.46 µs |
| lead-ppsi | 3 | ptpd | 12.47 µs | 47.53 µs | 48.61 µs | 48.69 µs | -14.14 µs |
| lead-ppsi | 3 | statime | 1.88 µs | 5.04 µs | 5.28 µs | 5.28 µs | -2.16 µs |
| lead-ppsi | 4 | anyway | 4.18 µs | 16.00 µs | 16.71 µs | 16.72 µs | -3.09 µs |
| lead-ppsi | 4 | anyway-main | 34.71 µs | 43.25 µs | 43.35 µs | 43.35 µs | -34.03 µs |
| lead-ppsi | 4 | anyway-swnoise2 | 4.84 µs | 9.47 µs | 9.54 µs | 9.54 µs | -3.98 µs |
| lead-ppsi | 4 | ppsi | 160.88 µs | 909.13 µs | 933.00 µs | 934.88 µs | 254.72 µs |
| lead-ppsi | 4 | ptp4l | 2.98 µs | 10.33 µs | 18.31 µs | 18.84 µs | -2.84 µs |
| lead-ppsi | 4 | ptp4l-linreg | 3.65 µs | 18.07 µs | 37.40 µs | 37.58 µs | -1.44 µs |
| lead-ppsi | 4 | ptp4l-twin | 1.75 µs | 6.51 µs | 13.63 µs | 14.14 µs | 1.28 µs |
| lead-ppsi | 4 | ptpd | 14.19 µs | 67.40 µs | 69.17 µs | 69.64 µs | 14.68 µs |
| lead-ppsi | 4 | statime | 4.41 µs | 11.54 µs | 11.72 µs | 11.72 µs | -4.10 µs |
| lead-ppsi | 5 | anyway | 3.07 µs | 7.54 µs | 7.61 µs | 7.61 µs | 2.19 µs |
| lead-ppsi | 5 | anyway-main | 28.37 µs | 40.58 µs | 41.37 µs | 41.44 µs | -28.45 µs |
| lead-ppsi | 5 | anyway-swnoise2 | 3.75 µs | 11.07 µs | 11.28 µs | 11.29 µs | -3.96 µs |
| lead-ppsi | 5 | ppsi | 204.95 µs | 998.42 µs | 1.03 ms | 1.03 ms | -309.66 µs |
| lead-ppsi | 5 | ptp4l | 1.16 µs | 6.35 µs | 6.96 µs | 7.02 µs | 0.97 µs |
| lead-ppsi | 5 | ptp4l-linreg | 5.24 µs | 17.08 µs | 22.81 µs | 31.73 µs | -5.00 µs |
| lead-ppsi | 5 | ptp4l-twin | 1.38 µs | 6.61 µs | 8.43 µs | 8.46 µs | 0.31 µs |
| lead-ppsi | 5 | ptpd | 40.00 µs | 170.50 µs | 176.31 µs | 176.60 µs | -53.20 µs |
| lead-ppsi | 5 | statime | 2.26 µs | 6.31 µs | 6.41 µs | 6.41 µs | -1.36 µs |

