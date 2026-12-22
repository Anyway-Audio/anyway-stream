<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# Measuring `anyway phc sys` against phc2sys

How to show, on one machine with a PTP hardware clock (a Raspberry Pi 5's
Ethernet port, an Intel i210 or i226), whether `anyway phc sys` keeps the
system clock closer to the card's clock than linuxptp's phc2sys does: same
hardware, same duration, runs interleaved, the same judge for both, and
the judge's own noise estimated. Every step but the last needs root.

**The servo on trial is not in this repository's main yet.** Below, "the
adaptive servo", `--servo adaptive`, the configurations `a1`, `a8` and
`a8m`, `anyway-servo bench` and `anyway-servo replay` with that servo are
those of the pull requests that hold it: this repository's 155, and
Anyway Base's 6 (with its RESULTS.md, named below). `anyway phc sys` here
steers with the Kalman servo (`k1`) or with PI (`p1`), and the first
comparison to make with it is `--configs l1,k1`.

## What is known before the runs

From the six recorded runs of 2026-12-21 (a Pi 5, `PTP_SYS_OFFSET_EXTENDED`,
5 brackets, 1 Hz, 600 s each; aes-coordination `notes/phc-cmp*`), replayed
through `anyway-servo replay`, and from the clock modelled on them
(`anyway-servo bench`; anyway-ptp-servo's RESULTS.md, "The system clock"):

* What sets the RMS while the clock is quiet is the reading noise (white,
  18 to 19 ns per reading) against the clock's wander (random-walk FM
  about 1.75 × 10⁻⁹ at 1 s). phc2sys's PI passes most of each reading's
  noise into the clock; at 1 Hz no servo can do much better: a Kalman
  filter told the true model has a p99 of 42 ns where PI has 51
  (modelled), and the adaptive servo 43.
* What makes the tail is moments when the clock's rate moves, the
  "episodes" below: some five readings whose brackets are about 55 ns
  narrower, and a rate that moves by some 75 ppb over six seconds. Each
  of the four `anyway phc sys` runs had one and phc2sys's two had none,
  so those runs did not compare tails fairly.
* No reading was late: the widest of 3600 judge brackets is 1074 ns. So
  scheduling (SCHED_FIFO, CPU affinity) has nothing to remove at this
  load; step 4 checks it under load.
* In 540 samples the p99 is the fifth or sixth largest, so one episode
  sets it. The 66 against 60 ns of 2026-12-21 is within the noise (95 %
  bootstrap intervals 55 to 71 and 54 to 64). Hence longer, repeated,
  interleaved runs here.
* The levers that remain are more information per second: reading more
  often (8 a second: p99 17 ns modelled, against 43 at 1 s) and, if each
  bracket's error is independent, the mean of a reading's brackets
  instead of the narrowest (with 18 ns per bracket, the mean of five
  would halve the error). Both rest on the reading noise staying white
  and independent, which step 1 measures.

Step 1 on a Pi 5 (2026-12-22): the narrowest bracket's noise is 19.0 ns
at 16 readings a second and 18.8 at 1; the mean of the brackets' is 7.7
and 8.5 ns per half of 12 (about 5.5 and 6.0 for a full reading of 24),
the median's 10.9 and 11.5. The mean's TDEV at 16 a second falls as
white noise (2.99 / 2.07 / 1.44 / 1.08 ns at 1 to 8 readings) until the
wander shows from 32 readings. Both levers hold on that card. (A half's
7.7 ns and a full reading's TDEV of 3 ns do not fit independent
brackets, which would give 5.5: the halves differ by more than chance,
and why is not known.)

Step 2 on the same Pi 5 (2026-12-22, 2 rounds of 600 s, `l1,a1,l8,a8m`;
settling to 100 ns in 1 to 2 s for all four). Median / p99 / p99.9 / RMS
ns:

| config | judged by the narrowest (judge noise 19.2) | judged by the mean |
|---|---|---|
| `l1` phc2sys -R 1 | 19 / 60 / 77 / 25.5 | 14.5 / 42.3 / 61 / 18.8 |
| `l8` phc2sys -R 8 | 15 / 44 / 56 / 19.7 | 6.2 / 25.3 / 38.4 / 9.8 |
| `a1` ours, defaults | 16 / 47 / 59 / 21.2 | 7.8 / 28.7 / 39.4 / 11.6 |
| `a8m` ours, 8 Hz, mean of 24 | 16 / 35 / 39 / 18.3 | 2.2 / 7.9 / 9.6 / 3.2 |

RMS less the judge's noise in quadrature (19.2 ns for the narrowest; 3.0
for the mean, step 1's TDEV at one reading): `l1` 16.8 / 18.6, `a1` 9.0 /
11.2, `l8` 4.4 / 9.3, `a8m` under the narrowest judge's floor / 1.1. The
two judges rank all four alike.

**Can the mean judge flatter `a8m`?** `a8m` steers to the same
estimator the mean judge uses, so in part, yes:

* *Fast errors are not shared.* The judge and the servo read in
  different ioctl calls. Step 1's TDEV of mean readings falls as white
  noise from 62.5 ms to 0.5 s (ratios 0.69, 0.70, 0.75 against 0.707),
  so errors that change that fast do not repeat from one reading to the
  next.
* *Slow errors are shared, and no bracket judge sees them.* A reading
  error that drifts over seconds is followed by the servo and cancelled
  in the judge. All configurations have this in common, but not equally:
  a faster servo follows more of it, and `a8m` alone also follows what
  is particular to the mean. So the mean judge's 3.2 ns is agreement
  with that reading, not proof of 3 ns against the card's true time.
* *A bias between the estimators* (the narrowest's middle against the
  mean's) would sit as a constant offset: `a8m` would read 0 by the mean
  judge and the others `b`. `a8m`'s RMS under the narrowest judge, 18.3
  ns, is no more than that judge's own noise, so `|b|` is likely small,
  but that noise is itself an estimate (0.9 ns above the RMS here) and
  gives no sharp bound. `ptp-perf-report.py` now measures `b` with no servo in it
  (the narrowest less the mean on each judge reading) and prints each
  configuration's signed mean offset. Re-running the report on the
  existing directory gives it, with no new run.
* *A judge on another ioctl.* `--second-judge basic` adds a judge on
  `PTP_SYS_OFFSET` (the kernel's bracket, not the driver's), half a
  second out of phase. Its systematic errors are not those of the
  servos' `PTP_SYS_OFFSET_EXTENDED` readings. Report it with `--judge2`.

No judge on a Pi 5 is free of the bracket method. The card offers no
`PTP_SYS_OFFSET_PRECISE`. A pulse from the card's pin, timestamped by
the system clock through a GPIO interrupt (pps-gpio), has microseconds
of jitter. On an Intel i210/i226 behind a PCIe root port with PTM,
`anyway phc offset --method precise` is a cross-timestamp judge that is
independent of every estimator. Whether the TimeHAT's i226 on a Pi 5
offers it is **UNVERIFIED**; one `--count 5` run shows it (the method is
printed).

### H1: 3 rounds of 900 s, 2026-12-22, and its verdict

The first held-out run (the rule is below, "The held-out check"; it was
not changed for this data). **Both questions: undecided.** Nothing here
shows that `anyway phc sys` beats phc2sys at one reading a second.

**A**, `a1` against `l1`, by the mean of the first judge's brackets:

| | `a1` ours, 1 Hz | `l1` phc2sys -R 1 | |
|---|---:|---:|---|
| p99, pooled | 40.6 | 39.7 | fails |
| 95 % interval of the difference | | | -6.6 to +29.2: fails |
| p99, each round | 44.0 / 39.7 / 36.5 | 38.9 / 40.2 / 37.2 | fails |
| median | 8.9 | 13.1 | holds |
| p99.9 | 106.8 | 47.4 | not in the rule |
| largest | 131.5 | 47.9 | not in the rule |
| p99 without episodes | 31.3 | 39.7 | decides nothing |

A.2 holds at both spans: the adaptive servo's RMS is lower than PI's in
12 of 12, mean p99 59.6 against 60.6 and 39.8 against 43.9. On the `a1`
logs alone its p99 is higher than PI's in 4 of 6.

**B**, `a8m` against `l8`, by the second judge: p99 70 against 79 ns,
interval -12 to -8, lower in all three rounds, narrowest less mean +1.25
ns: all hold. Settling, 99 against 2 s: fails.

Episodes in rounds 1 to 3: `a1` 3 / 1 / 2, `a8m` 0 / 2 / 1, `l1` 1 / 0 /
0 (within its first seconds), `l8` 2 / 0 / 3.

What was found in it afterwards, none of which changes the verdict:

* **The tail of `a1` is its episodes, and `l1` met none after its first
  seconds.** On the same noise the gap is smaller, but it is there:
  replaying `a1`'s logs against the judge's own readings gives back its
  live figures (p99 40.6, p99.9 107), and gives PI 43.0 and 75. The
  adaptive servo had settled on a quiet filter and met the change late.
* **An episode is a change of rate and not a false step**, so the
  servo now takes the narrow bracket as a warning and follows more
  closely for ten seconds (p99.9 67 replayed; anyway-ptp-servo's
  RESULTS.md, "The episodes"). Doubting the step made it worse (163).
  This was tuned on H1, so H1 cannot test it.
* **The failed settling was the judge.** See the next section.

### Two programs reading the card at once

In `r3-a8m` the second judge had four readings about 1 µs low (t = 72,
93, 98 and 186 s) with brackets three times as wide. In each, all but one
or two of the 24 brackets are 3.45 µs wide for the usual 1.17. That is
what waiting for another reader between two reads looks like: the wait
falls before the card is read, so the middle of the bracket is early by
half of it. The other reader was `a8m` itself:

* 87 of that judge's readings had two or more such brackets, in all the
  other eleven runs together 28.
* The last was at t = 373 s. At t = 376.0 s `a8m` was once 171 ms late
  and its readings moved by 46 ms against the judge's; there were none
  after. The judge ran 0.5 s after the first, four of `a8m`'s eighths of
  a second, so the two had stayed in step.
* `a8m`'s own readings beside them were not disturbed: their brackets
  were 1037 or 1055 ns as ever, and their offsets within 1 ns of the
  others' in the mean. None of its 21,603 readings was wider than 1055.

So: `PTP_SYS_OFFSET_EXTENDED`, which `anyway phc sys` uses, does not count
the wait, as the driver reads the system clock next to the card's.
`PTP_SYS_OFFSET` does. **A user's tool that reads the same card by
`PTP_SYS_OFFSET` can be up to about 1 µs off when it reads at the same
moment as `anyway phc sys`**, and would do the same to another. By chance
that is rare (a reading of 24 brackets takes some 30 µs, 8 times a
second), but programs that read on whole fractions of a second can stay
in step for minutes. On a card with no `EXTENDED`, our own servo falls
back to `PTP_SYS_OFFSET` and is open to it too. The second judge now
runs 0.56 s after the first.

## Step 0: the machine

* Build `anyway` from the branch under test (`cargo build --release -p
  anyway-cli`) and install linuxptp (phc2sys 4.2 was used before).
* Let the board warm for 15 minutes under its usual load before step 2,
  and leave the CPU governor as it is (the report records it and the
  temperature at the start and after each run). A run on a cold board
  is a different experiment (step 4).
* The scripts are run through `sh` and `python3` as written here, so a
  copy that lost their exec bits (a `git archive` tarball, say) works
  as it is.
* Nothing else may steer the system clock: the scripts stop chrony,
  ntpd and systemd-timesyncd with `--stop-time-daemons` and start them
  again at the end; they refuse while phc2sys, ts2phc or timemaster run.

* **A card's clock far from the system clock.** The script refuses when
  the card's clock is more than a second from the system clock (on
  TAI − UTC), as following it moves the system clock that far. On a
  machine whose card follows a PTP leader that is not traceable (a
  device that kept its own time, say: one Pi 5 at the bench follows an
  AVIO 1.26 s off), pass `--force`: both programs then put the system
  clock on the card's time for the runs, the comparison is as valid
  (it is of the system clock against the card, not against UTC), and
  chrony or timesyncd, started again at the end, bring it back. Do not
  run it so on a machine whose wall clock others rely on meanwhile.

## Step 1: the reading noise (10 minutes, steers nothing)

```sh
sudo systemctl stop systemd-timesyncd chrony 2>/dev/null   # so the clock is free
sudo ./anyway phc offset --phc eth0 --samples 24 --brackets \
    --interval 0.0625 --count 9600 > noise-16hz.txt
sudo ./anyway phc offset --phc eth0 --samples 24 --brackets \
    --interval 1 --count 600 > noise-1hz.txt
sudo systemctl start systemd-timesyncd 2>/dev/null          # whichever was running
python3 -I scripts/phc-read-noise.py noise-16hz.txt
python3 -I scripts/phc-read-noise.py noise-1hz.txt
```

It prints the noise of one reading made from half the brackets, for the
narrowest bracket (phc2sys's choice), their mean and their median, from
the two halves of the same reading, and the TDEV of the series of full
readings. Read it as:

* **mean against narrowest**: if the mean's figure is well under the
  narrowest's (under 0.8 of it), `--estimator mean` is worth having by
  default; if they are equal, the brackets' errors are not independent
  and the narrowest stays.
* **TDEV**: falling as 1/√τ over the first few taus at 16 readings a
  second is white reading noise, what reading more often averages away;
  if it does not fall, faster reading buys less than the model says.

## Step 2: the interleaved comparison (3 h 45 min)

```sh
sudo sh scripts/ptp-perf-compare.sh --anyway ./anyway --phc eth0 \
    --configs l1,a1,l8,a8,a8m --rounds 3 --seconds 900 --second-judge basic \
    --stop-time-daemons
```

Configurations (`--configs`):

| Name | Command | What it compares |
|---|---|---|
| `l1` | `phc2sys -s PHC -c CLOCK_REALTIME -O -37 -R 1 -N 5 -m -q` | phc2sys's defaults |
| `a1` | `anyway phc sys --servo adaptive --phc PHC --utc-offset 37` | ours, with the servo on trial (1 s, narrowest of 5) |
| `l8` | phc2sys with `-R 8` | phc2sys reading as often as `a8` |
| `a8` | `a1` with `--interval 0.125` | the rate lever |
| `a8m` | `a1` with `--interval 0.125 --samples 24 --estimator mean` | rate and the mean of the brackets |
| `k1` | ours without `--servo` | our defaults (the Kalman servo, 1 s, narrowest of 5) |
| `p1` | ours with `--servo pi` | should match `l1`: a check of the bench itself |

Each round runs every configuration once, in an order rotated by one
each round, so drift of the board over the hours falls on all of them
alike. Before each run the script puts the system clock 50 µs ahead and
its frequency adjustment to 0 (`--no-perturb` leaves it as the last run
left it), so every run starts the same way: a step on the first update
and about 22 ppm of frequency to learn. During each run `anyway phc
offset --samples 24 --brackets` judges once a second. A shorter check,
40 minutes: `--configs l1,a1 --rounds 2 --seconds 600`.

## Step 3: the report (no root)

```sh
python3 -I scripts/ptp-perf-report.py ptp-perf-YYYYMMDDTHHMMSSZ --mean-judge-noise 3.0
python3 -I scripts/ptp-perf-report.py ptp-perf-YYYYMMDDTHHMMSSZ --mean-judge-noise 3.0 --judge2
```

`--mean-judge-noise` is step 1's TDEV at one reading for the mean (3.0 ns
on the Pi 5). The split-half figure overstates a full mean reading's
noise there.

For each configuration, pooled over its runs after the first 120 s
(`--settle S` changes it): n, median, p99, p99.9 and largest |offset|,
RMS, the RMS less the judge's own noise (estimated from the judge's
brackets: the difference between the narrowest of its even and of its
odd brackets), the p99 of each run, and the worst settling time to
1 µs and to 100 ns (held for 60 s). Then the same with the judge's
offsets made from the mean of its brackets (less judge noise, if step 1
found the brackets independent).

What counts as beating phc2sys: at the same read rate (`a1` against
`l1`, `a8` against `l8`) and at each program's defaults (`k1` against
`l1`), a lower pooled p99 and p99.9, with every run's p99 under
phc2sys's median run's, no worse median, and no slower settling. The
judge's noise is common to both and narrows the gap: compare the "RMS
less judge noise" column for the size of the real difference.

## The held-out check: written before its data was seen

Written 2026-12-22, while the first held-out run was still going and
before its author had seen any of it. The adaptive servo's settings
(which filters, the 32 s averaging time, the gate, the steering time)
were chosen on the six runs of 2026-12-21, so those runs cannot say
whether it is better than PI. This says beforehand which runs can, and
what they must show. The text and the settings do not change once a
held-out run has been looked at; a change makes a new servo, which needs
new runs.

**What is under test**: `AdaptiveConfig::default()` as at Anyway Base
0fe2457b. The code that decides is the same as in Stream bea5f7b2,
99e23de5 and be3b8a7b, which the bench runs were built from.

**The data**

| Set | Runs | Standing |
|---|---|---|
| tuning | the six of 2026-12-21 | never evidence for the servo |
| seen | 2026-12-22, 2 rounds of 600 s | made after the settings were fixed, but its results were known when this was written: supporting only |
| H1 | 2026-12-22, 3 rounds of 900 s, `l1,a1,l8,a8m`, same Pi 5 | held out |
| H2 | another day, 4 rounds of 900 s, the same configurations, on a second Pi 5, with `--log-machine` | held out |

H1 decides for that one Pi 5. A claim about "a Raspberry Pi 5" needs H2
as well. Every completed run counts. A run is left out only if a program
crashed, a time daemon ran beside it, or its judge has fewer than 95 %
of its readings, and then its whole round is left out and that is said.

*Added after H1 was judged (undecided), before H2:* the servo was
changed (it takes a narrow bracket as a warning, and after an independent
review its handling of outliers was mended), tuned on the six runs and
on H1. By the paragraph above it is a new servo, and H2 alone tests
it: Anyway Base 21fb696b (use its `anyway-servo` for A.2). The second
judge's phase was moved from 0.5 to 0.56 s. The questions, the figures
and the limits are unchanged.

*Also before H2, after the episode test:* H2's four rounds run with the
governor the board comes with, as H1 did and as users have it. The
governor is the same for every configuration of a comparison; it is
never what tells one arm from another. After them come two more rounds of
`l1,a1` with the governor `performance` for both. They decide nothing:
they show how much of each program's tail is the governor's.

**Question A: is the adaptive servo better than PI?** `a1` against `l1`:
the same rate and the same reading. Both conditions:

1. *Live.* p99 of |offset| after 120 s, by the mean of the first judge's
   brackets (neither program steers to that): lower for `a1` in the
   pooled runs and in every round, and the 95 % interval of the pooled
   difference is wholly below 0. The interval is a moving-block bootstrap
   within each run (blocks of 60 s, 10,000 draws, seed 1), because
   neighbouring readings are not independent. Besides: median no more
   than 1 ns worse, worst settling to 100 ns no more than 1 s slower.
2. *Replayed.* PI and the adaptive servo on the same noise: the programs'
   own logs of `l1` and `a1` through `anyway-servo replay`, after 120 s.
   With the 16 s and with the 8 s stand-in for the truth alike, the
   adaptive servo's RMS is lower in at least five of six logs (seven of
   eight for H2), and the mean of its p99s is no higher.

**Question B: should 8 readings a second and the mean of 24 brackets be
the default?** `a8m` against `l8`, by the second judge
(`PTP_SYS_OFFSET`), narrowest bracket, which neither steers to: the
conditions of A.1. Besides, the narrowest less the mean, over all of the
first judge's readings, is within 2 ns of 0. Without a second judge the
set cannot answer B.

**The outcomes**, for each question:

* *Pass*: every condition holds.
* *Fail*: the interval of A.1 is wholly above 0, or PI has the lower RMS
  in the majority of the replayed logs for both stand-ins.
* *Undecided*: anything else. It is reported as undecided, not as a near
  pass, and the next set is judged alone by the same rule.

(*Also added after H1:* the adaptive servo is not the default meanwhile;
the Kalman servo stays it, as it was. The next sentence says what a
failure does to that.) If A fails, `anyway phc sys` defaults to `--servo
pi`. While A is
undecided, the adaptive servo is not called better than phc2sys's. B
passing on H1 alone does not change the default: that waits for H2.

The program that applies this rule, `scripts/ptp-perf-heldout.py`, was
written after it and also before any held-out data had been seen (tried
on made-up readings only):

```sh
python3 -I scripts/ptp-perf-heldout.py DIR --anyway-servo PATH/anyway-servo
```

**Episodes.** An episode is three or more judge readings in a row whose
narrowest bracket is at least 40 ns under the run's median. Each run's
count is reported. They are part of the result and stay in the figures
above. The same figures without them (from an episode's first reading to
60 s after its last) are printed beside, to show how much of a difference
is luck in who met more of them, and decide nothing.

## What are the episodes? How to find out

An episode: the narrowest bracket drops from about 1055 to 1000 ns (1037
to 981 with 24 brackets) for some five readings. The free clock's rate
starts to move at about that moment, is some 75 ppb slower six seconds
later, and most of that is gone a minute or so on. The runs that read 8
times a second show it plainly. The phase it leaves does not come back,
so it is no error of the reading.

What moves is the *difference* of two clocks: the system clock's crystal,
or the card's clock, if a program steers it.

**What the first hour of watching showed** (2026-12-22, the same Pi 5,
nothing steering either clock, 14,400 readings):

* Four episodes after the first seconds, at 72, 1626, 2114 and
  2276 s. In each the CPU ran at 2.4 GHz for five seconds, against 1.5
  GHz the rest of the time. Every second with a narrow bracket was within
  one second of such a one, and there was no stretch at 2.4 GHz without
  narrow brackets. So **the narrow bracket is the CPU's clock**, raised
  by the `ondemand` governor.
* The rate followed each of the three that had a steady stretch before
  them: about 70 ppb slower after seven to nine seconds, and back after a
  minute. (The first came while the rate was still settling: by one
  exponential of 251 s, which fits the kernel working off the stopped
  time daemon's last correction, at its setting of 256 s.)
* Ruled out: our servo, and any other steering (there was none); a
  program steering the card's clock (its adjustment did not move, and no
  program had the card open at the start).
* Not found: what makes the governor act. Interrupts, context switches
  and new processes were no higher in those seconds, and the journal has
  nothing at those times.
* In H1 the same signature (narrower by the same 56 ns) came about 3.5
  times an hour, as here (4 in the hour). `l1` met none after its first
  two minutes in 39 minutes, where about two or three were to be
  expected: a chance of some one in ten. H1 had no machine log, so that
  its episodes have this cause is inferred. Its verdicts stand.

**Then they were made on purpose** (2026-12-22, the same Pi 5, an hour).
The clock is held at 1.5 GHz, and every three minutes one of four things
is done for five seconds: nothing, the clock raised, one CPU kept busy,
or both.

```sh
sudo sh scripts/ptp-episode-test.sh --anyway ./anyway --phc eth0
python3 -I scripts/ptp-episode-report.py episodes-YYYYMMDDTHHMMSSZ
```

Median change of the rate 4 to 8 s after the start, without the first
round: nothing −3 ppb, clock −75, load −46, both −175. The bracket
narrowed (by 55 to 74 ns) each time the clock was raised, and at no other
time. So the narrow bracket is the CPU's clock, and the rate moves for
load as well. That looks like heat (the order is the sensor's, and both
do more than the sum), but nothing measured the crystal, and the supply
voltage would have the same order. **A fixed governor would take away the
narrow brackets and the clock's share, not the load's**: at the highest
clock, load still made about 100 ppb.

The first round is left out: the kernel was still working off 4.1 ms from
the time daemon the script had just stopped (one exponential of 63.4 s,
from 64.6 ppm). The report now leaves out by itself an event whose rate
was not steady before it. `anyway phc sys` cancels such a remainder when
it starts, and phc2sys's first run in H1 shows none.

**What to log**, in every run from here: `--log-machine 3` (the card's
frequency adjustment, temperature, CPU clocks, governor, idle entries, interrupts, context switches,
processes started, network softirqs, once a second) and the judge's
brackets, as now. Beside it, by hand:

* before and after a run, `cat /proc/interrupts` and `cat
  /sys/module/pcie_aspm/parameters/policy`, and on a Pi `vcgencmd
  get_throttled`;
* over a run, `journalctl -f -o short-monotonic` into a file, for timers
  and services that start at an episode;
* `fuser -v /dev/ptp0` once at the start: who else has the card's clock
  open.

**First, watch without steering**, for an hour (as root, from the
repository's folder; `eth0` and `/dev/ptp0` as the card is named):

```sh
sudo sh -c '
  systemctl stop systemd-timesyncd chrony 2>/dev/null
  D=watch-$(date -u +%Y%m%dT%H%M%SZ); mkdir $D
  fuser -v /dev/ptp0 > $D/who.txt 2>&1
  cat /proc/interrupts > $D/interrupts-before.txt
  cat /sys/module/pcie_aspm/parameters/policy > $D/aspm.txt 2>&1
  timeout 3610 journalctl -f -n 0 -o short-monotonic > $D/journal.txt 2>&1 &
  timeout 3605 python3 -I scripts/ptp-machine-log.py --cpu 3 --phc /dev/ptp0 > $D/machine.txt 2>&1 &
  cat /proc/uptime > $D/start-uptime.txt
  taskset -c 0-2 ./anyway phc offset --phc eth0 --samples 24 --brackets \
    --interval 0.25 --count 14400 > $D/offset.txt
  cat /proc/interrupts > $D/interrupts-after.txt
  wait; systemctl start systemd-timesyncd; echo $D'
```

(Start chrony again instead, where that is what ran.) If episodes come, the servo has no part in them, and every test
below can be made this way, with nothing at risk. If none come in three
hours, go on with `a1` steering.

**Then one change at a time.** Count episodes per hour with the change
and without it, in alternate hours (without, with, without, with, ...),
at least until ten have been seen without it. A change *rules its
candidate in* if the episodes stop with it and come back without it. It
*rules it out* if they go on at a like rate. With ten expected and none
seen, chance is out of the question; with three expected and none seen
it is one in twenty. "Fewer" is neither.

| Candidate | The one change | In the log, if it is the cause | Undo |
|---|---|---|---|
| A program steering the card's clock | stop the one `who.txt` names (the PTP follower), and let the card's clock run free | `phc_ppb` moves at the episode | start it again |
| CPU clock (governor) | `echo performance` into every `/sys/devices/system/cpu/cpufreq/policy*/scaling_governor` | `khz` changes at the episode's first reading | write the old governor back |
| CPU idle states | write 1 into every `cpu*/cpuidle/state[1-9]*/disable`, where there are any | `idle` counts change at the episode | write 0 back |
| PCIe link power management | `echo performance > /sys/module/pcie_aspm/parameters/policy`; if the kernel refuses, boot with `pcie_aspm=off` | nothing: the log cannot see the link, only this change shows it | the old policy, or the old command line |
| Interrupts on the reading CPU | give the network card's interrupts to one CPU (`/proc/irq/N/smp_affinity_list`) and run the judge on another with `taskset`; stop `irqbalance` if it runs | `intr` or `net_rx` jumps at the episode | the old affinity list |
| Another reader of the card's clock | stop what `fuser` showed. The other way round is quicker: start a second `anyway phc offset --interval 0.125` and see whether it *makes* episodes | the brackets of one reader change when the other starts | stop it |
| A timer or service | `systemctl stop` the timer the journal names, or all of them for the test | `forks` and `ctxt` jump, and the journal has a line there | start them again |
| Heat | none: it cannot be switched. Load one CPU for a minute, on purpose, and compare the clock's rate with `temp_mC` | the rate follows `temp_mC` by seconds, and the bracket does not change | - |

Order: what the log points at first; if it points at nothing, the
program that steers the card, then the governor, then ASPM, then another reader, then interrupts. The governor
comes early because it could give both signs: a faster read, and more
heat. Two changes at once show nothing. If a cause
is ruled in, the finding is about that machine's setting, and the fix is
advice in `docs/phc-tools.md`, not a change to the servo.

## Step 4 (optional): load, real-time scheduling, a cold start

* Load: run `stress-ng --cpu 4 --io 2 --timeout 4h` in another terminal
  during step 2 (both programs see it).
* Real-time: `--rt` runs both programs under `chrt -f 50`.
* A cold start: after the board has been off for half an hour, `--rounds
  1 --seconds 1800 --configs a1,l1`; then again `--configs l1,a1` on the
  next cold start (the order matters while it warms).

## The ptp4l follower and ts2phc, offline

Their servos are compared by replaying their own logs through
`anyway-servo replay` (anyway-ptp-servo): it takes the program's own
steering out of the recorded offsets and closes the loop again with PI,
the Kalman servo and the adaptive one, on the same noise. Record:

```sh
# The follower on the house leader's domain, every Sync printed: summary
# interval equal to the leader's logSyncInterval (-3 for 8 a second).
sudo ptp4l -i eth0 -s -m --domainNumber DOMAIN --summary_interval -3 > ptp4l.log
# The same with the clock left free (pure open-loop data), 10 minutes:
sudo ptp4l -i eth0 -s -m --domainNumber DOMAIN --summary_interval -3 --free_running 1 > ptp4l-free.log
# ts2phc on the TimeHAT, as it runs at the bench (its per-pulse lines):
sudo ts2phc ... -m > ts2phc.log
```

Then, on any machine:

```sh
# in a clone of https://github.com/Anyway-Audio/anyway-base
cargo build --release -p anyway-ptp-servo
target/release/anyway-servo replay ptp4l.log --source hw
target/release/anyway-servo replay ptp4l-free.log --source hw --free-running
target/release/anyway-servo replay ts2phc.log --source pps --label /dev/ptp0
```

The follower only listens (`-s`); never serve PTP from a test on domain 0.

## The offline tools

* `anyway-servo replay LOG` reads ptp4l, ts2phc and phc2sys logs and
  `anyway phc sys` / `anyway ptp sys` status lines. `--oscillator W,R`
  and `--steer N` set the Kalman servo's model and steering time.
* `anyway-servo bench` runs the servos at several read rates on the
  clock modelled from the Pi 5 runs, with the true error known:
  `--rates`, `--seconds`, `--seeds`, `--noise NS` (the reading noise:
  give step 1's figure), `--rwfm A`.
