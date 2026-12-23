<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# Measuring our PTP clock against the others

How to show whether Anyway Stream's PTP clock meets, beats or falls short
of the other PTP programs one can run: as a follower, as a leader and in
the election. `phc-perf-protocol.md` (pull request #155) is about the
other half, a card's clock to the system clock (`anyway phc sys` against
`phc2sys`), and is not repeated here.

The measures and the pass rule below were written on 2026-12-22, before
any run of the length they ask for was read. What had been seen by then:
runs of 60 to 90 s made to get each program started, one of which showed
our follower about 20 µs off where ptp4l was within 1 µs. No threshold was
changed after a result. Two things were, both of the set-up and for every
program alike: the interoperability pairs start 1 ms off, not 5 to 20 (two
programs that slew their start were still on the way after 75 s), and the
election runs last 150 s, not 90 (ptp4l, watching, takes about 45 s to
settle on a new leader).
The results are in [ptp-comparison-results.md](ptp-comparison-results.md).

## The programs

All are **black boxes**: their binaries are run, and set up from their
manual pages, `--help` and shipped example configurations. Their source is
not read, whatever its licence. Two are built from source in a container,
unread, as nobody packages them.

| Program | Version | Licence | Where from | In mode (a) | In mode (b) |
|---|---|---|---|---|---|
| `anyway ptp sys`, `anyway ptp` | this branch, and `main` | AGPL-3.0-or-later | built here | yes | yes |
| linuxptp `ptp4l` | 4.4 | GPL-2.0 | Fedora 45 | yes, PI and `linreg` servos | yes |
| `ptpd` | 2.3.1 | BSD-2-Clause | Debian 13 | yes | software stamps only: it has no others |
| `statime` | 0.5.0 | Apache-2.0 or MIT | its release | yes | yes |
| PPSi (CERN, White Rabbit) `ppsi` | wrpc-v4.2 | LGPL | built unread, `unix_defconfig` | yes | software stamps only |
| `sfptpd` (AMD Solarflare) | 3.11 development | BSD-3-Clause | built unread | **no**: it refuses a virtual link | yes |

Later PPSi versions (wrpc-v5.0, wr-switch-sw-v6.1) build, and crash
(SIGSEGV) as they start to follow a leader over UDP, without our clock
library loaded too, so the last that runs is used.

Left out, and why:

* **Meta's `ptp4u` and `sptp`** (facebook/time): unicast only, with their
  own simplified exchange; there is no multicast follower to compare.
* **OpenAvnu / Excelfore gPTP**: IEEE 802.1AS only (Ethernet frames, peer
  delay on every hop), a profile we do not claim.
* **NQPTP** (Shairport Sync): listens to a leader's clock for AirPlay; it
  neither sends Delay_Req nor steers.
* **Windows' and macOS's own PTP clients**: not on this machine's system.
* **PTP in microcontroller systems** (Zephyr, FreeRTOS, lwIP ports): need
  their boards.
* **ptpv2d, OpenPTP**: unmaintained for over a decade, not packaged.

Commercial programs, **not measured by us**; the figures are the makers':

| Program | Published figure | Source |
|---|---|---|
| FSMLabs / Keysight TimeKeeper Client | "up to sub-microsecond precision"; whether with a card's stamps is not said | [data sheet](https://www.keysight.com/se/en/assets/3121-1333/data-sheets/TimeKeeper-Client-by-FSM-Labs.pdf) |
| Greyware Domain Time II (Windows) | "low double-digit microsecond accuracy" with PTP | [comparison page](https://greyware.com/software/domaintime/v5/overview/w32time.asp) |
| Timebeat; Oregano syn1588 PTP stack with software stamps; Oscilloquartz SoftSync | no figure found for software stamps | |

## Two modes

**(a) Simulated machines on this one**: network namespaces, real packets,
software timestamps, simulated clocks. Any Linux machine, an ordinary
user. This is where every program meets every other under the same
impairments.

**(b) Two Raspberry Pis**: real cards, a card's timestamps, real clocks,
root. This is where the accuracy that hardware gives is measured.
[Commands](#mode-b-two-raspberry-pis).

### Mode (a): how it works, and what it cannot show

`scripts/ptp-compare/run.py` runs each *cell* (one scenario, one round) in
new user, network, mount and PID namespaces (`unshare -Urnm...`). The
machine's interfaces are not in there, and the kernel refuses any setting
of its clock from there. A bridge in one namespace is the switch; each
node is a namespace with a veth cable to it, `eth0`.

* **Clocks.** Each program is loaded with `vclock_preload.so`
  (`LD_PRELOAD`), which stands between it and the C library's clock calls:
  it reads and steers a simulated `CLOCK_REALTIME`, and reads a simulated
  `CLOCK_MONOTONIC_RAW`, that run on a simulated crystal (a fixed error of
  up to 30 ppm, a random walk of 1 ppb a root-second, a 20 ppb, 15-minute
  sine), and the kernel's packet stamps are brought onto that clock as the
  program reads them. So every servo steers a clock it believes is the
  machine's, and none touches the machine's. A kernel facility the library
  does not simulate (the kernel's PLL, `adjtime`) is counted, and a run
  that used one is not accepted.
* **Paired.** In a scenario all the followers follow the same leader at
  the same time, on the same crystal (the same seed), starting equally far
  off. What the machine's load does to one round it does to all of them.
* **Impairments** are netem's, on the switch's side of each cable, so that
  they fall between the two stamps: a node's own egress queue comes before
  its departure stamp and would hide them. netem's inner queue is a FIFO,
  so jitter does not reorder packets, as in a switch.
* **A wired link.** `anyway` serves only on a link it knows to be wired,
  and a veth has no device behind it. `node.sh` shows every program a
  `/sys/class/net/eth0` with one.

What it cannot show: a card's or a driver's timestamping error; the cost
of a real clock's steering (a system call here answered in the program);
interrupt coalescing; switches' queues and transparent clocks; real
crystals and temperature; the absolute figures of any real machine. The
"network" is this machine's scheduler under whatever else it does, so the
figures compare programs and do not predict a network's accuracy.
`CLOCK_MONOTONIC` is left the host's (programs wait on it in the kernel),
so a program that timed PTP on it would be judged wrongly; none here does.

### The judge

In mode (a) the judge is arithmetic: `vclockctl judge` evaluates every
simulated clock at one and the same reading of the host's
`CLOCK_MONOTONIC_RAW`, ten times a second, from the clocks' own state. It
reads nothing a program under test says, sends no packet and shares no
code with a servo.

* Its own noise: none beyond rounding to 1 ns.
* What it cannot resolve: nothing of the clocks, but the stamps that it
  does not judge carry an error of their own, common to every program:
  bringing a kernel stamp to the simulated clock takes a reading of two
  host clocks (the narrowest of 5 brackets, tens of ns). Differences under
  **100 ns** are therefore never called a win or a loss in mode (a).
* **How much two runs of the same program differ** is measured, not
  assumed: `ptp4l-twin` is ptp4l a second time with the same settings, in
  every run. If the rule below calls the twins different, the round count
  is too small, and that is reported.

In mode (b) the judge is described with the commands.

## Measures

*Error* is the follower's clock less the leader's at the same instant,
less the whole seconds of TAI - UTC that programs treat differently on
an arbitrary timescale (taken once, at the end of settling; a step after
it counts in full).

| # | Measure | How |
|---|---|---|
| 1 | Steady accuracy | over 300 s after 120 s of settling: median, p99, p99.9 and largest of \|error\|, RMS, signed mean, and TDEV of the error at 1, 8 and 64 s |
| 2 | Time to lock | from the program's start, 5 to 20 ms off and up to 30 ppm fast or slow, until \|error\| is under 100 µs, and under 20 µs, and stays there for 60 s |
| 3 | The leader's time steps 3 s | time until \|error\| is under 100 µs for 60 s |
| 4 | The link is lost for 30 s | largest \|error\| meanwhile; time from the link's return to under 20 µs for 60 s |
| 5 | A better leader appears, 200 µs off; later it dies | time to be within 100 µs of the leader that should lead, for 60 s, both ways |
| 6 | Holdover | the leader is gone: \|error\| 60 s and 300 s later against its clock, which goes on |
| 6a | The leader's clock is slewed while it leads (added 2026-12-22, after the campaign, for a fault found on a Raspberry Pi) | as an NTP client slews it: -179 ppm at once, dying away over 256 s, later +10 ppm: the largest \|error\|, the time over 10 µs, and for a program that states how far off it may be, the share of the time that was true |
| 7 | Packet delay variation | measure 1 with 300 µs ± 100 µs (Pareto) each way |
| 8 | Loss | measure 1 with 10 % of packets lost each way |
| 9 | Asymmetry | 100 µs to the follower, 300 µs from it: any end-to-end follower must be 100 µs ahead; measured is the departure from that |
| 10 | Load | measure 1 on 100 Mbit/s links with bursts of up to 20 full packets, 40 % of the link |
| 11 | Leader quality | measure 1 of ptp4l, statime and every other follower under each leader; from a capture at a follower: the intervals of Sync (mean, p99 departure) and the error of the origin times against the leader's clock |
| 12 | Interoperability | our clock, and ptp4l as the yardstick, with every program each way; E2E and P2P; IEEE 1588 default rates (1 Sync a second) and AES67 media rates (8). Locks: from 1 ms off, \|error\| under 200 µs for the last 15 s of 75 |
| 13 | Election | two clocks that may both lead, either one better: only the better announces after 20 s; it is killed: time until the other's first Sync. (How a follower takes a change of leader is measure 5. It is not judged here: a clock of ours that takes over carries on the time of the leader it followed, so its own clock is not what it serves) |
| 14 | Hostile messages | our fuzz corpus, mutated and cut messages, bad TLV lengths, an Announce with stepsRemoved 255, one single better Announce, another domain's flood, a better leader that never sends Sync, Delay_Resps with absurd intervals. For each: alive after, largest \|error\| during and for 12 s after |
| 15 | A crowd | Delay_Reqs of 100, 1000 and 5000 followers, one a second each: share answered, median and p99 answer time |
| 16 | Cost | CPU time a second and resident memory, in the steady scenarios |

Message rates are the same for all: Sync 1 or 8 a second, Delay_Req 1 a
second, Announce every 2 s, time-out 3 (`anyway` with its AES67 defaults
announces every second as leader; that is what it ships). Everything else
is each program's default, but for: ptp4l's `step_threshold 0.128`, which
is `anyway`'s default policy, as its own never steps after the start; and
ptpd's `clock:step_startup`, as it would otherwise slew the start.
`scripts/ptp-compare/impls.py` has every setting.

## The pass rule

For one scenario, one measure and one other program, each round gives the
ratio of our figure to theirs. Over R rounds:

* **Win**: the median ratio is 0.90 or less, ours is lower in at least
  R − 1 rounds (in all, when R is under 5), and the median difference is
  over the floor (100 ns; 1 s for times to lock).
* **Loss**: the same the other way round (1/0.90 or more, higher in
  R − 1).
* **Tie**: anything else. A tie is said to be a tie.

A program that never locks in a round has an infinite figure there. A
round where a program crashed counts as that program's failure, not as a
missing run.

* **Meets** another program: no loss to it on median, p99 or p99.9 in any
  steady scenario, nor on the time to lock, recovery and holdover.
* **Exceeds** it: meets it, and wins on median and p99 in at least half
  of the steady scenarios.
* **Meets (exceeds) all**: does so for every program on the list.
* Interoperability, elections and hostile messages are pass or fail, each
  listed; one failure of ours with a program that others work with is a
  loss.

R is 5 for the steady scenarios, leaders and events. Every run is
reported, with the ones we lose, and the report ends in an error naming
any that is missing. The raw logs stay with the report.

## Running mode (a)

```sh
cargo build --release -p anyway-cli
sh scripts/ptp-compare/prepare.sh ~/ptp-tools        # once; needs podman, dnf or apt, cc
python3 scripts/ptp-compare/run.py --tools ~/ptp-tools \
    --anyway target/release/anyway --out ~/ptp-runs --rounds 5 --jobs 4
python3 scripts/ptp-compare/report.py ~/ptp-runs > report.md
```

A broken campaign is taken up where it stopped by the same command.
`--suite steady,leaders,events,interop,election,hostile,crowd` and
`--only NAME` take a part. `--anyway-extra main` follows a second build of
ours beside the first (`~/ptp-tools/anyway-main`).

## Mode (b): two Raspberry Pis

What it decides that mode (a) cannot: whether we meet ptp4l, statime and
sfptpd **with a card's timestamps**, where the figures are tens of
nanoseconds; and, with software timestamps, whether mode (a)'s order holds
on real cards and crystals.

**The judges.** Two, both running through every run, neither steering:

1. `ptp4l` with `free_running 1`, on a domain of the judge's own, against a
   second leader on the first Pi: this card's clock less the leader's, from
   the cards' stamps, at 8 a second. Its servo has no part in it; the
   offset is arithmetic on four stamps.
2. `anyway phc offset`: this system clock less this card's.

Their sum is the system clock's error, whichever clocks the program under
test steers (ptp4l steers the card's, `anyway ptp sys` only the system's).

* Noise: about 8 ns a stamp on the card (its clock's period) and, on a
  Pi 5, 19 ns a reading of the narrowest bracket (measured 2026-12-22,
  phc-perf-protocol.md). Every program is judged through the same noise.
  Under 5 ns nothing is called a win or a loss.
* It cannot resolve a constant error common to all: the asymmetry of the
  cable, the switch and the cards' own latencies. Both judges read each
  signal at its own instant; the sum is interpolated over at most 125 ms.
* Judge 1 is a competitor's program. It is used for its arithmetic only;
  if its verdict is ever close, repeat with `anyway ptp --measure
  --ptp-hardware-timestamps required` on the judge's domain, whose
  `card_offset_ns` is the same quantity by our code.

**What must be installed**, on both: `linuxptp` (ptp4l, phc2sys, phc_ctl).
On the second also `nftables`, `python3`, `ethtool`, `podman`, a C
compiler, `rpm2cpio` and `cpio` for `prepare.sh`, and the `anyway` binary of
the branch under test. Both Pis on one switch (or one cable), wired; name
the interface that has the PTP hardware clock (`ethtool -T eth0`).

On the **first Pi** (the leader), from a checkout of this branch:

```sh
sudo systemctl stop ptp4l phc2sys 2>/dev/null     # if they run
sudo sh scripts/ptp-compare/pi.sh leader --iface eth0 --domain 110
```

On the **second Pi** (the follower):

```sh
cargo build --release -p anyway-cli
sh scripts/ptp-compare/prepare.sh ~/ptp-tools
sudo systemctl stop chrony systemd-timesyncd 2>/dev/null
# A trial first: two configurations, one round.
sudo sh scripts/ptp-compare/pi.sh follower --iface eth0 --domain 110 \
    --anyway target/release/anyway --tools ~/ptp-tools \
    --configs ah,lh --rounds 1 --seconds 300 --holdover 60 --out pi-trial
# The campaign.
sudo sh scripts/ptp-compare/pi.sh follower --iface eth0 --domain 110 \
    --anyway target/release/anyway --tools ~/ptp-tools \
    --configs ah,lh,sh,fh,as,ls,ss,pd,pp --rounds 3 --seconds 900 --holdover 300 \
    --out pi-campaign
sudo systemctl start systemd-timesyncd            # whichever was running
```

and at the end, on the first Pi, `sudo sh scripts/ptp-compare/pi.sh stop`.

**Length.** Each run is 20 s of the judges alone, `--seconds`,
`--holdover` and about 5 s to stop. The trial is 2 × 385 s, 13 minutes; the
campaign 27 × 1225 s, 9 h 11 min. `--configs ah,lh,sh --rounds 5` answers
the hardware question alone in 15 × 1225 s, 5 h 6 min.

**What each run decides:**

| Runs | Decides |
|---|---|
| `ah` against `lh`, `sh`, `fh` | whether we meet them with a card's stamps: median, p99, p99.9, time to 1 µs, holdover |
| `as` against `ls`, `ss`, `pd`, `pp` | whether mode (a)'s software result holds on real cards |
| the holdover part of each | the drift when the leader's messages stop, `anyway`'s holdover frequency against the others' |

Nothing leaves on domain 0, and `pi.sh` refuses it. `pi.sh` has not been
run on a Pi yet: its first use is the trial above. **UNVERIFIED** until
then: that several PTP programs share ports 319 and 320 and the card's
stamps there (they do in mode (a), with software stamps), and that sfptpd
accepts the Pi's Ethernet.

## Mode (c): two builds of ours, side by side

Which of two builds of `anyway` reads the leader's time better on a real
network: both follow at the same moment, on the same packets, with software
stamps. The judge is the card's stamps: `ptp4l` with `free_running 1` (this
card's clock less the leader's) and `anyway phc offset` (this system clock
less the card's), as in mode (b). No clock is set or steered on either
machine; the cards' stamping mode is changed by `ptp4l` and put back.

It uses one domain, 110, refuses to start if another clock announces there,
and ends if one comes. Stop anything that uses either card's stamps or clock
first. **UNVERIFIED on a Pi** until the first ten minutes have run: tested
in network namespaces, with a stand-in for the card.

Both Pis: `linuxptp`, `python3`, `ethtool`, and the three files `pi-side.sh`,
`pi-side-report.py` and `pi-config.py` in one directory. The second Pi also has
the two binaries, here `./anyway-a` (without the change) and `./anyway-b`
(with it).

1. First Pi, in a terminal of its own:

   ```sh
   sudo sh pi-side.sh leader --iface eth0
   ```

   After 25 s: `leading on domain 110 as` and its identity. It stays until
   Ctrl-C, and then says `the card's stamping mode is as it was`.

2. Second Pi, ten minutes:

   ```sh
   sudo sh pi-side.sh quiet --iface eth0 --a ./anyway-a --b ./anyway-b --seconds 600 --out side-trial
   ```

   `the leader is` and the same identity; after 30 s `both judges work` and
   `all builds follow; 600 s from` the time; at the end the table, with
   about 550 readings a build, then `the card's stamping mode is as it was`.
   If something is wrong it ends within a minute and says what.

3. Second Pi, the hour:

   ```sh
   sudo sh pi-side.sh quiet --iface eth0 --a ./anyway-a --b ./anyway-b --seconds 3600 --out side-quiet
   ```

   The same, with about 3550 readings a build and six parts of ten minutes.

4. Only when nothing on the same switch is being recorded or relied on: this
   puts up to 800 Mbit/s each way on it. `iperf3` on both Pis and on a third
   machine.

   ```sh
   sudo sh pi-side.sh load --iface eth0 --a ./anyway-a --b ./anyway-b --seconds 3600 --out side-load --nothing-is-recorded yes
   ```

   It prints two `iperf3` commands: start the first on the first Pi and the
   second on the third machine, within 20 s. The table's first line says what
   the link really carried.

5. First Pi: Ctrl-C.

**The table**: for each build the median, 99th percentile, largest and RMS
error of the time followed; its mean and the RMS about it (software stamps
have a constant asymmetry of their own, the same for both builds); how often
the true error was within what the build states; processor time; and in how
many of the seconds, and of the parts of ten minutes, b was nearer the
leader. The parts decide: neighbouring seconds are not independent.
`python3 -I pi-side-report.py side-quiet side-load` prints it again.

A third build goes in with `--c PATH`. A second table says what each build's
servo would have made of this clock, from the copy that `--observe` steers:
two builds that follow alike and steer differently differ only there.
