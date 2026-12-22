# The card-clock tools: `anyway phc`

Two tools for a network card's PTP hardware clock (PHC, `/dev/ptpN`), in
the roles linuxptp's `phc2sys` and `ts2phc` play, and a measure. Linux
only. They serve no PTP. For the system clock on a PTP leader's time
without a card clock (ptp4l -S's role), see [ptp-sys.md](ptp-sys.md).

| Command | Role | Changes |
|---|---|---|
| `anyway phc sys` | the system clock (`CLOCK_REALTIME`) kept in step with a PHC (phc2sys) | the system clock |
| `anyway phc gnss` | a PHC disciplined from a GNSS receiver's pulse per second, each second named by its NMEA (ts2phc) | the PHC, the pin, the external timestamp channel; nothing with `--observe` |
| `anyway phc offset` | the system clock read against a PHC, once a second | nothing |

They are written from the kernel's interface (`linux/ptp_clock.h`,
Documentation/driver-api/ptp.rst), the NMEA 0183 sentence formats and the
documented behaviour of linuxptp's programs (their manual pages), not from
linuxptp's code. The servos are `anyway-ptp-servo`'s (`adaptive` by
default for `sys`, Kalman for `gnss`; `--servo pi` for one that behaves
as linuxptp's default PI servo). The
cores do no I/O and are tested with synthetic readings, pulses and
sentences (`crates/anyway-stream/src/phc_tools`).

`anyway_stream::phc_tools` re-exports `anyway_ptp_servo::ServoKind`, so
anyway-ptp-servo is part of anyway-stream's public API: a breaking
change to `ServoKind` is one to anyway-stream too, and the two are
released together.

## `anyway phc sys`

```
sudo anyway phc sys --phc eth0            # or /dev/ptp0, or 0
```

* Reads the PHC against the system clock with `PTP_SYS_OFFSET_PRECISE`
  where the card offers it (the card latches both clocks), else the
  narrowest of `--samples` (default 5) `PTP_SYS_OFFSET_EXTENDED` brackets,
  else of `PTP_SYS_OFFSET`'s. `--method` forces one. `--estimator mean`
  takes the mean of the brackets not stretched by an interrupt instead
  of the narrowest (phc2sys takes the narrowest): it helps by the square
  root of their number if each bracket's error is independent, which
  `scripts/phc-read-noise.py` measures on a card
  ([phc-perf-protocol.md](phc-perf-protocol.md), step 1). Until it has
  been, the default stays the narrowest.
* The servo, by default `adaptive` (anyway-ptp-servo's `AdaptiveServo`):
  a bank of Kalman filters, from an OCXO's wander to a hot Pi's, steering
  from whichever has lately predicted the readings best, so no
  `--oscillator` is needed and a clock whose wander changes as it warms
  is followed. Replayed on the six recorded runs of a Raspberry Pi 5
  (2026-12-21, 1 Hz), its p99 is at or under phc2sys's PI servo's in
  each, where the Kalman servo with the crystal model had 130 and 160 ns
  against PI's 92 and 59 while the board warmed (`anyway-servo replay`;
  the figures are in anyway-ptp-servo's RESULTS.md, "The system clock").
  `--servo kalman` and `--servo pi` are the others.
* Steers the system clock through `clock_adjtime`: the frequency each
  update (at most 500 ppm, the kernel's limit), and a step when the first
  offset is beyond 20 µs (as phc2sys). At the start it cancels an offset
  the kernel is still slewing for another program (with the kernel's PLL
  still on, as the kernel takes `ADJ_OFFSET` only then; a note gives the
  offset it found) and then turns the PLL off, so that only its frequency
  moves the clock. When it stops it leaves the holdover frequency set.
* With `--servo kalman`, the Kalman servo models the clocks as uncompensated crystals
  (random-walk FM 3 × 10⁻⁹ at 1 s, white FM 1 × 10⁻⁹), not with the
  servo crate's defaults, which assume a frequency sixty times steadier
  and let the offset wander by hundreds of ns on a Raspberry Pi 5 (see
  `phc_tools::CRYSTAL_RWFM_ADEV_1S` for the measurement).
  `--oscillator` (on `sys` and `gnss`) picks another model:

  | `--oscillator` | White FM, ADEV at 1 s | Random-walk FM, ADEV at 1 s | From |
  |---|---|---|---|
  | `crystal` (default) | 1 × 10⁻⁹ | 3 × 10⁻⁹ | measured on a Raspberry Pi 5 |
  | `tcxo` | 3 × 10⁻¹⁰ | 3 × 10⁻¹⁰ | typical, not measured; class 7 capped at 20 s (see holdover under `gnss`) |
  | `ocxo` | 1 × 10⁻¹⁰ | 1 × 10⁻¹¹ | typical, not measured; class 7 capped at 20 s (see holdover under `gnss`) |
  | `WFM,RWFM` | as given | as given | your own measurement |

  The TCXO and OCXO figures are for the class, from published datasheet
  figures (Meinberg's oscillator table for the 24 h free-running drift,
  taken as a random walk; SiTime's SiT5356 Super-TCXO and Micro Crystal's
  standard OCXO for the short term; the sources are in
  `phc_tools::Oscillator`). Give your part's own numbers when you have
  them.

  Choosing: a model steadier than the clock is the worse mistake. On a
  clock that wanders more than about three times the crystal model (a
  Raspberry Pi running hot, its frequency moving with load and
  temperature), the PI servo (`--servo pi`) follows it more closely than
  the Kalman servo. Measure the free clock's Allan deviation (replay a
  run through `anyway-servo`, or `anyway phc offset` while nothing
  steers), take a model at or a little above it, and if the clock's
  wander changes beyond that, use PI or `adaptive`. The Kalman servo's
  advantage is holdover: PI states no bound, so `gnss` with PI has no
  class 7.
* `--interval` (default 1 s, as phc2sys's `-R 1`) is the biggest lever:
  on the clock modelled from the Pi 5 runs, reading 8 times a second
  takes the p99 from 43 to 17 ns (`anyway-servo bench`), if the reading
  noise stays white at that rate (step 1 of the protocol checks it).
* Refuses while chronyd, ntpd, ntpsec, openntpd, systemd-timesyncd,
  timemaster, phc2sys or another `anyway phc sys` runs: two programs
  steering one clock fight. `--alongside` runs anyway.
* TAI − UTC: a PHC keeps TAI (PTP's timescale) and the system clock UTC.
  The figure comes from `--utc-offset`, else the leap-second file
  (`/usr/share/zoneinfo/leap-seconds.list`, while it has not expired), else
  the kernel's (`adjtimex`'s `tai`, when set), else 37 (in force since
  2017-01-01). Each status line names its source. `--phc-utc` for a PHC
  that keeps UTC.
* Leap seconds: it never steps the system clock for one itself. With the
  figure from the leap-second file, it arms the kernel for the leap due
  at the end of the UTC day (`STA_INS` or `STA_DEL`, set on that last
  day, at the card's UTC time) and the kernel inserts or deletes the
  second at midnight. It arms from 10 s into the last day and disarms
  10 s after midnight, so that a system clock still seconds off the card's
  at the start can neither have the leap made a day early nor lose it. In
  those 10 s after midnight it only keeps a leap it armed before
  midnight and never arms one afresh (started then, it would arm a leap
  the kernel makes at the next midnight, a day late); and when it stops
  after a leap's midnight it clears the arming it made.
  The figure is looked up at each reading's PHC time (not at the system
  clock's, which it steers), and readings within 2 s of the leap's edge,
  or where the figure changed, are passed over (`passed_over` on the
  status line), so the servo never sees the second. At the start it
  clears a leap left armed (stale, as nothing else steers the clock); the
  table arms its own again at once if one is due. It clears only a leap
  it armed itself: with `--alongside` a leap another program (chronyd,
  say) armed is left alone, at the start and after. With the figure from
  `--utc-offset` or the kernel, it arms nothing: a figure given by hand
  stays, so after a leap second the system clock is left 1 s off UTC
  until it is run again with the new figure (the kernel's figure moves
  with a leap the kernel makes, if another program armed it).
* Prints a line a second (`state`, `offset_ns`, `freq_ppb`, `method`,
  `window_ns`, `utc_offset`, `utc_offset_source`, steps, failures). States:
  `starting`, `locking`, `locked`, `holdover` (readings failing for 3 s).

`anyway phc offset --phc eth0 --count 600` measures the same offset and
changes nothing: the judge `scripts/phc2sys-compare.sh` uses for both
programs. `--brackets` adds every bracket of each reading
(`raw=OFFSET:WINDOW,...`), for `scripts/phc-read-noise.py`.

## Comparing it with phc2sys

The full protocol, interleaved runs of several configurations of both
with the judge's own noise estimated, is
[phc-perf-protocol.md](phc-perf-protocol.md)
(`scripts/ptp-perf-compare.sh`, `scripts/ptp-perf-report.py`). The
quick A-B-A:

`scripts/phc2sys-compare.sh` runs `anyway phc sys` and then phc2sys
(`-s PHC -c CLOCK_REALTIME -O -37 -R 1 -N 5`), each for 600 s, on one
machine, while `anyway phc offset` judges both; it prints the median and
99th percentile of |offset| after a settling time, over the whole run, and
as each program reported it. Run as root:

```
sudo scripts/phc2sys-compare.sh --anyway ./anyway --phc eth0 --stop-time-daemons --aba
```

`--stop-time-daemons` stops chrony (and the like) for the runs and starts
it again at the end. `--aba` runs ours again after phc2sys. Both programs
read the card the same way (best of 5); the judge does too, so a bias of
the bracket's middle (EXTENDED) is shared by all three and does not show:
on a card with `PTP_SYS_OFFSET_PRECISE` there is none.

## `anyway phc gnss`

```
sudo anyway phc gnss --phc eth0 --pin 0 --channel 0 --nmea-serial /dev/ttyAMA0 --baud 9600
```

* `--pin P --channel C`: sets pin P to external timestamps on channel C
  (`PTP_PIN_SETFUNC`); without `--pin` the pins are left as they are.
  Enables the channel (`PTP_EXTTS_REQUEST2`, strict about the edges, or
  `PTP_EXTTS_REQUEST` where the kernel or driver cannot be strict), and
  disables it at the end. A driver that cannot be strict (Intel's igb and
  igc among them) stamps both edges whatever is asked; with both edges
  unpaired the first event seen would fix the phase, perhaps on the wrong
  edge, a pulse width (often 100 ms) off, while claiming lock. So on such
  a driver it refuses to run without `--pulse-width`. Where a driver says
  which edge an event was (the event's flags), events of the other edge
  are dropped.
* `--edge falling` for a board whose PPS line is inverted. `--pulse-width
  MIN:MAX` (ms, such as `50:150`) stamps both edges and takes a pulse only
  as a pair of edges that far apart, its first edge on time (whatever the
  polarity: the active part of a PPS is under half a second). Either way a
  pulse not a whole number of seconds after the last one (within
  `--spacing-tolerance-us`, default 1000, plus 100 ppm of the gap) is
  dropped, until three in a row agree, when the filter follows them.
* Labels: the RMC or ZDA sentence that comes within 900 ms after a pulse
  names its second (from a serial port, `--nmea-serial`, or from gpsd,
  `--gpsd [HOST:PORT]`). Checksums are required. ZDA has no fix field: a
  receiver that sends only ZDA is followed on its pulses and labels alone
  (an RMC is what says a fix was lost). An RMC with status `V`
  (no fix) stops the pulses being used until an RMC says `A` again, with
  or without sentences in between. Once locked, a label that disagrees
  with the clock's own count of seconds is passed over until three in a
  row agree with each other (then the clock steps to them); a pulse with
  no sentence is labelled from the count, but only while sentences keep
  coming: after 5 s with none, pulses are dropped (`untraceable` on the
  status line) and a locked clock goes to holdover. If the serial port or
  gpsd's connection ends, it stops with an error (leaving the holdover
  frequency set) rather than run on unlabelled pulses.
* Leap seconds: TAI − UTC as for `sys`, and also the receiver's count
  through gpsd (`leapseconds`, taken only from 18, the figure since 2017:
  a receiver that has not decoded it may say 0) when no better source is
  there. A sentence naming second 60 moves the figure by one after it; so
  do three labels in a row disagreeing by the same one second from
  00:00:00 of 1 January or 1 July on (a single such label is passed over
  as any other). The status names the source (`leap-seen(...)` after a
  leap).
* Holdover: no pulse for 2.5 s (or a receiver without a fix, or no
  sentence for 5 s) after lock: the servo's holdover frequency is set.
* Clock quality (`class`, `accuracy`, `variance` on each line), only what
  is shown:
  * locked: class 6; accuracy from the receiver's stated accuracy
    (`--receiver-accuracy-ns`, its datasheet's figure) plus the measured
    tracking error (|mean| + 3σ of the last 16 offsets), and unknown
    (0xFE) without it; variance from the offsets' variance;
  * holdover: class 7 while the servo's own bound on the error (3σ, the
    Kalman servo's) is within `--holdover-limit-ns` (1000) and for at
    most `--holdover-max-s` (4 h); accuracy from that bound; variance
    unknown. How fast the bound grows is the oscillator model's
    (`--oscillator`). In the simulated holdover of the tests (a clock
    locked for 90 s, then no pulses) the bound was, at 60 s and 300 s:
    crystal 4708 and 47 920 ns, `tcxo` 510 and 4875 ns, `ocxo` 71 and
    356 ns. So at the default 1000 ns limit the bound allows class 7 for
    about 20 s with the crystal model, between one and five minutes with
    the TCXO figures, and longer with `ocxo`; with the crystal model on a
    TCXO board the bound is pessimistic.

    These bounds assume the frequency does not step when holdover starts.
    It may: the antenna lost as the board's temperature changes, say. In
    the tests' simulation with the TCXO figures (locked 300 s, then no
    pulses, a 1000 ns limit), class 7 lasted 102 s and the true error at
    its end was 52 ns with no step, 1072 ns with a 10 ppb step and
    2092 ns with 20 ppb. With the OCXO figures it is worse, as the bound
    grows slowly: class 7 lasted 912 s, and with a 10 ppb step the error
    passed the bound within 2 s and reached 9138 ns. So until holdover
    has been measured, both presets, `--oscillator tcxo` and
    `--oscillator ocxo`, state class 7 for at most 20 s from the last
    pulse, whatever `--holdover-max-s` says: about the crystal model's
    own time in class 7, so a preset steers better than the crystal
    model but never claims class 7 for longer (20 s × 50 ppb is 1000 ns,
    so a step of up to about 50 ppb, the most a cheap TCXO is judged
    likely to show, stays near the limit by arithmetic; not simulated).
    Once you have measured holdover (below), give the figures as numbers
    (`--oscillator 3e-10,3e-10` for the TCXO's, `1e-10,1e-11` for the
    OCXO's) to lift the cap: numbers are not capped, and the same step
    limit holds for them. Before trusting class 7, measure holdover itself: lock, cut the
    PPS to the card for 5 to 10 minutes, and compare the free-running
    error, against a reference that keeps running (the receiver's own
    pulse on another input, or a second clock), with the bound stated
    over those minutes. An Allan
    deviation alone is not enough: it says nothing of a step when the
    pulses stop. The PI servo has no bound, and
    observing has no servo: with them there is no holdover, the clock goes
    straight to free running (with PI still on its holdover frequency);
  * otherwise free running: 248, 0xFE, 0xFFFF.
* `--observe`: sets no pin, enables nothing, steers nothing. It reads the
  pulse events another program (ts2phc) enabled: Linux 6.7 and later give
  each reader of a clock its own copy of them; on an older kernel it
  refuses, as it would take them from that program (`--alongside` runs
  anyway, for a clock nothing else reads). With `--no-nmea` each second is
  taken from the PHC's own time, which the other program keeps right.
* Refuses while ts2phc, ptp4l, phc2sys, timemaster or another `anyway phc
  gnss` (not observing) runs, unless `--observe` or `--alongside`: each
  can steer a PHC. They may be steering another card's: `--alongside` is
  for then. `--alongside-ptp4l` lets only ptp4l run beside it (ptp4l as
  a grandmaster on this card reads its clock and does not steer it, the
  appliance's normal set-up); the others still refuse.
* A read of the events never waits (the descriptor is non-blocking), so
  another reader taking them between `poll` and `read` on an older kernel
  cannot stall it. On an error it still leaves the holdover frequency set
  (and `sys` likewise).

## Tuesday 2026-12-22: side by side with ts2phc on the TimeHAT

linuxptp stays the appliance's real path until ours measures better. So
on Tuesday ours runs **read-only (`--observe`)** on the same PHC and the
same pin as ts2phc: it sets no pin, enables no channel and steers nothing.
It reads its own copy of the pulse events and reports what it would state.
A second pin would need the PPS wired to two of the card's pins, which the
board does not do as far as we know. So the second-pin option is not
used.

### Before starting

1. `uname -r` must be 6.7 or later. Before 6.7, readers share one event
   queue and ours would take pulses from ts2phc. On an older kernel, do not
   run ours on the board: record ts2phc's log only (step 4).
2. From the appliance's ts2phc configuration, note the PHC (`/dev/ptpN` or
   its interface), the pin and channel (`ts2phc.pin_index`,
   `ts2phc.channel`), the polarity and pulse width
   (`ts2phc.extts_polarity`, `ts2phc.pulsewidth`), and where NMEA comes
   from (`ts2phc.nmea_serialport` or gpsd). Ours takes the same values.
3. NMEA: two readers cannot share one serial port. If ts2phc reads the
   port itself, run ours with `--no-nmea`: the seconds come from the PHC,
   which ts2phc keeps right. If gpsd owns the port, run ours with
   `--gpsd`: it then checks the labels too.

### The run (an hour or more)

```
anyway phc gnss --observe --phc PHC --channel C [--edge falling] \
    [--pulse-width 50:150] --no-nmea|--gpsd \
    --receiver-accuracy-ns DATASHEET_NS > anyway-gnss.txt
ts2phc ... -m   # as the appliance runs it; keep its log: ts2phc.txt
```

Ours needs read access to `/dev/ptpN` only (no root, no capabilities).

### What to compare

1. **Offsets, second by second.** Our `offset_ns` against ts2phc's own
   offset for the same pulse. Both come from the same event, so they
   should agree to within a nanosecond or two. A difference is a labelling
   or arithmetic fault in ours. Report how many seconds differ by more
   than 10 ns, and the median and p99 of |offset| from each.
2. **Labels.** `labels_disagreed` stays 0. With `--gpsd`, `label` is the
   UTC second and `utc_offset` and `utc_offset_source` say where TAI − UTC
   came from. Check it against the appliance's (ptp4l's currentUtcOffset).
3. **Pulses.** `pulses` keeps up with the seconds elapsed. `bad_width` and
   `off_spacing` stay 0 on a clean signal. If either counts, note when,
   with ts2phc's log at that time.
4. **The servo, offline.** Replay ts2phc's log through `anyway-servo`
   (anyway-ptp-servo's replay) for Kalman against PI on the same pulses.
5. **Quality.** Our `class`, `accuracy` and `variance` against what the
   appliance's ptp4l announces (its GRANDMASTER_SETTINGS_NP through pmc
   on ptp4l's local socket, or a follower's PARENT_DATA_SET). The truthful-quality rule says the
   announced figures must not claim more than ours shows.
6. **Holdover drill (only with the owner's agreement, as it disturbs the
   appliance).** Disconnect the antenna for 10 minutes. Ours should go to
   `holdover` within 3 s, at class 7 with an accuracy from the Kalman
   bound (unknown when observing: no servo of ours runs, so there is no
   bound), and back to `locked` after reconnection. Compare with what
   ts2phc and ptp4l do and announce over the same minutes.

### When ours may steer

Only after the comparison matches, and in a window the owner agrees to:
stop ts2phc, run `anyway phc gnss --phc PHC --pin P --channel C
--nmea-serial PORT --alongside-ptp4l` (or `--gpsd`; `--alongside-ptp4l`
because the appliance's ptp4l stays up as the grandmaster on that card),
and compare its offsets and quality
over the same hours of day in an A-B-A with ts2phc. That is not part of
Tuesday.
