# The system clock on PTP: `anyway ptp sys`

`anyway ptp sys` keeps a computer's system clock (`CLOCK_REALTIME`) on a
PTP leader's time: the role linuxptp's `ptp4l -S` plays on a machine
whose network card has no PTP hardware clock (PHC), and that `ptp4l`
plus `phc2sys` play together on one that has. Linux only. It follows
only: it never announces, never sends a Sync and never answers a
Delay_Req, whatever else the command line says.

| Command | Role | Changes |
|---|---|---|
| `anyway ptp sys` | the system clock follows the PTP leader (ptp4l -S) | the system clock |
| `anyway ptp sys --observe` | the system clock measured against the leader, and what the servo would do | nothing |
| `anyway phc sys` | the system clock follows a card's PHC (phc2sys); see [phc-tools.md](phc-tools.md) | the system clock |

It is written from IEEE 1588, the kernel's interface (`clock_adjtime(2)`)
and the documented behaviour of linuxptp's programs (their manual pages),
not from linuxptp's code.

## How it works

Nothing new measures PTP. The engine's own follower (the one every
`anyway receive` and `send` uses, `anyway_stream::follower` on sockets
through `PtpService`) follows the best leader in the domain, with the
card's hardware timestamps where it has them and software timestamps
(the kernel's) where it does not, and fits the leader's time to this
machine's `CLOCK_MONOTONIC_RAW`, which no clock discipline moves. That
fitted time stands in for a card's clock: once a second it is read
against the system clock (the system clock read between two readings of
the raw clock) and handed to the same discipline `anyway phc sys` drives
from a card (`phc_tools::sys::SysSync`): the same servos, step policy,
holdover and leap second handling. Because the fit runs on the raw
clock, steering the system clock does not feed back into what is
measured.

The engine is made a follower's by construction
(`phc_tools::ptp_sys::follow_only`): `Serve::Never`, no management
answers, the card's clock never steered. The only messages it sends are
its Delay_Reqs (or, with `--ptp-delay-mechanism p2p`, the peer delay
exchange the link needs). A loopback test (`crates/anyway-stream/tests/ptp_sys.rs`)
asks it to serve by quality on a link given as wired, runs it alone past
the 6 s a serving clock listens, then beside a leader, captures every
message on the test's group and ports, and checks that it sent nothing
while alone and nothing but Delay_Reqs after.

## Which leader it follows

Only a leader that says its time is traceable (flagField
`timeTraceable` set, IEEE 1588-2019 7.6.2.8: its time comes from a
primary reference such as GNSS) on the PTP timescale is followed. A
free-running leader may hold any time of day: a Dante unit at clockClass
248 serves its own idea of the time, which may be years off, and
following it would move the system clock there. Such a leader (or one on
an arbitrary timescale) is measured (`system_offset_ns`) and never
steered to: the status says `no_reading=untraceable` (or
`arbitrary-timescale`), the clock holds over on its last frequency, and a
note says why once. **On a network led by a Dante unit, this is what
happens by default**, and is correct: its time is not known to be UTC.

`--untraceable` follows such a leader anyway (a network whose
grandmaster is known to be set from NTP, say), and even then does not
steer to it at any reading that finds the system clock further than
`--untraceable-limit-ms` (default 1000 ms; 0 for no limit) from it: the
status says `no_reading=too-far` and the clock holds over.

The limit is judged at each reading, on the offset measured then. It is
not a bound on how far the system clock moves over a run: a leader that
drifts away slowly, each reading within the limit of the last, is
followed all the way. It guards against a leader whose time of day is
plainly wrong when first heard, or that jumps. Given without
`--untraceable` it would do nothing, and is refused; so is a value that
is not a finite number of milliseconds.

`frequencyTraceable` alone is not enough: it says the leader's rate is
traceable, not its time of day, and this program sets the time of day.

A new leader (another grandmaster, or another leader port) restarts the
servo: its first decision steps the clock if it is more than 20 µs off,
as at the start, under the rules above and the step guard below. The
reading after each step is passed over (`passed_over`), as its
measurement may straddle the step.

## The step guard

PTP is not authenticated. Any clock on the domain can win the election
with a low priority1 and say its time is traceable, and the rules above
believe it. So that such a clock cannot set this machine's time of day
to anything it likes, **after the start no leader is stepped to further
than `--max-step-ms` (default 1000 ms)**, traceable or not:

* The start may step any distance: a clock not yet set may be years
  off. The start ends with the first step, with the first reading that
  finds the clock within the limit (it needs no such step), or after 4
  readings, whichever comes first.
* After it, a reading that finds the clock further from the leader than
  the limit is refused: the status says `no_reading=step-refused`, a
  note beginning `ALARM` says why once, and the system clock keeps its
  time, holding over on its last frequency, until the leader is within
  the limit again. Nothing is slewed towards it either.
* The same is done over the whole run. Each reading within the limit by
  itself, a leader could still walk the clock anywhere in small moves
  (0.9 s every half minute is 108 s in an hour). So the leader's time is
  also held against this machine's own steady clock
  (`CLOCK_MONOTONIC_RAW`, which nothing steers) from the first reading
  after the start: once it has moved further from where that clock puts
  it than the limit plus 100 ppm of the time run (0.36 s an hour), it is
  refused in the same way, by step or by slew. A machine whose own
  crystal is off by more than 100 ppm would refuse an honest leader
  after a time; none we know is.
* If the leader was right and this clock wrong, restart the program:
  its start steps there. `--max-step-ms 0` turns the guard off.

Why 1 s: it is above anything an honest network does after the start (a
change between two GNSS-locked grandmasters moves time by microseconds;
a machine waking finds its clock within what its hardware clock
drifted), below what harms (certificate validity, log order and timers
count in seconds), the size of the one large honest step there is (a
leap second mishandled somewhere), and the limit
`--untraceable-limit-ms` already had.

What the guard does not stop: a patient leader. Under the rule a
hostile leader that says its time is traceable can still move the clock
by the limit and 100 ppm of the time run, with the kernel told
synchronised all the while. Measured in simulation at the defaults:
9.45 s in a first day (one hop and the drift allowed), about 257 s in
30 days, about 52 minutes in a year. The guard bounds the rate, not the
total. Only an allow-list of grandmasters bounds the total; it is the
stronger guard where the grandmasters are known:

    anyway ptp sys --ptp-allowed-grandmaster 00-1D-C1-FF-FE-12-34-56

Give each grandmaster's clock identity as the status line prints it
(`leader=`; `:` or nothing between the bytes is read too), by repeating
the option or with commas, 64 at most. Start once with `--observe` and
no list to read the identities off the status line. An Announce that
names any other grandmaster is then dropped before anything reads it:
that clock is never a leader here, and a note names it (once, and again
no sooner than a minute later). With every listed grandmaster gone the
clock holds over; it does not fall back to an unlisted one.

A list with an identity in the old form (`FF-FE` in the middle) is said
in a note at the start: Anyway clocks up to 0.1.0-beta.7 had such
identities and have new ones since, so read an Anyway clock's identity
again after upgrading it. Another maker's clock keeps its own.

What the list does not do: PTP is not authenticated, so a clock that
copies a listed identity is taken for it. The list stops a
misconfigured or unknowing clock, and one that does not know which
identities are listed; the step guard above still bounds the rest.

After the machine sleeps, the limit is raised once by what a hardware
clock may have drifted in the time slept, taken as 100 ppm (0.36 s for
an hour, 8.6 s for a day), so that a laptop asleep for a weekend is put
right and a leader years off is still refused. The steady clock does
not count time asleep, so the run-long check starts afresh at the first
reading after a sleep.

## After a sleep

The follower's time is from before the sleep until its engine has
noticed the sleep and measured afresh, though it may still say it is
locked. Readings are passed over (`no_reading=after-sleep`) from the
sleep's first sign until the engine says it has acted on it, and the
servo starts afresh; nothing is stepped back by the time slept.

## What the kernel is told

While steering (not with `--observe`, and not with `--alongside`, where
the figures may be another program's), at every update:

* **Synchronised** (`STA_UNSYNC` clear, so `timedatectl` says
  "System clock synchronized: yes" and the kernel keeps the hardware
  clock set) only while all of these hold: the last update took a
  reading, the state is `locked`, and the leader says its time is
  traceable, on the PTP timescale, with a clockAccuracy that is a
  figure, and the path delay to it is measured. An untraceable leader followed with `--untraceable` never
  counts. Otherwise, and when the program stops (by a signal it
  catches, an error or a panic), `STA_UNSYNC` is set again. Killed
  outright (`kill -9`, power) it cannot: the kernel then goes on saying
  synchronised, its `maxerror` growing by 500 µs each second, until
  that reaches 16 s (about 9 hours), when the kernel sets `STA_UNSYNC`
  itself. Start it again, or anything else that keeps the clock, to
  put the status right sooner.
* The estimated error (`esterror`) is the offset left, or what the last
  eight usually were (their median) if that is more; the maximum
  error (`maxerror`) is that, the accuracy the leader announces, and
  the whole path delay (an asymmetric path can hide all of it). Nothing
  better is claimed than the leader gives. Unsynchronised, both are the
  kernel's own 16 s.
* TAI − UTC (`ADJ_TAI`, what `CLOCK_TAI` goes by) is set from the
  leader's currentUtcOffset when the leader says it is valid and it is
  the figure this run uses; otherwise it is left as it was.

## In place of `ptp4l -S`

| linuxptp | `anyway` |
|---|---|
| `ptp4l -i eth0 -S -s` | `sudo anyway --interface <eth0's IPv4 address> ptp sys` |
| `ptp4l -i eth0 -S -s --domainNumber 3` | `... --domain 3 ptp sys` |
| `ptp4l -i eth0 -H -s` and `phc2sys -s eth0 -c CLOCK_REALTIME -w` | `... ptp sys` (hardware timestamps are used where the card has them: `--ptp-hardware-timestamps auto`, the default; the card's clock is not steered) |
| `ptp4l ... -m` (offset, frequency, path delay printed) | one status line each update |
| `ptp4l ... --step_threshold 0.128` | `--step-limit-ms 128` (the default; `0`: never step after the first) |
| `ptp4l ... --first_step_threshold 0.00002` | always 20 µs |
| `ptp4l -E` / `-P` | `--ptp-delay-mechanism e2e` (default) / `p2p` |

`--interface` takes the interface's IPv4 address (`anyway interfaces`
lists them), as for every `anyway` command. The profile, delay mechanism,
timestamps and other `--ptp-*` options are the engine's, as for
`anyway ptp`. `--grandmaster`, `--priority1`, `--ptp-steer-card-clock`
and `--ptp-max-step` are refused (the last holds the engine's time; the
step rules here are `--step-limit-ms`, `--max-step-ms` and
`--untraceable-limit-ms`).

Steering needs `CAP_SYS_TIME` (root, or `setcap cap_sys_time`), and PTP's
ports 319 and 320 need `cap_net_bind_service`:

```
sudo setcap cap_net_bind_service,cap_sys_time+ep "$(command -v anyway)"
```

It refuses to steer while chronyd (but `chronyd -x`, which leaves the
clock alone), ntpd, systemd-timesyncd, phc2sys, timemaster, `ptp4l -S`,
`anyway phc sys` or another `anyway ptp sys` runs (two programs steering
one clock fight each other); `--alongside` runs it anyway. This is the
check `anyway phc sys` makes, shared. A ptp4l without `-S` on its
command line is not counted: on hardware timestamps it steers its card's
clock, not the system clock, and is the usual partner of phc2sys; one
whose configuration file asks for software timestamps is not seen, so
stop it first. Nor are these seen: a hypervisor's guest time sync
(Hyper-V's `hv_utils`, in the kernel; VMware's `vmtoolsd`; QEMU's
`qemu-ga`, when the host asks it to set the time), or a program in
another PID namespace (outside a container this runs in). When `/proc`
cannot show every process (mounted `hidepid`, or a container) a note
says the answer may be incomplete.

The engine is started first, so that a port it cannot have refuses
before the system clock is taken over. To hand the
system clock from chrony to PTP, stop chronyd first
(`sudo systemctl stop chronyd`), or have chrony read a PHC as a
reference clock instead where the card has one.

At the start it cancels an offset the kernel is still slewing for
another program and turns the kernel's PLL off, so that only its own
frequency moves the clock; when it stops it leaves the holdover
frequency set. It steps the clock at the first update when it is more
than 20 µs off, and later only when it is more than `--step-limit-ms`
off (default 128 ms); otherwise it slews, at most 500 ppm (the kernel's
limit). The leap second is armed in the kernel from the leap-second file
as for `anyway phc sys`.

TAI − UTC comes from `--utc-offset`, else the leap-second file
(`--leap-file`, default `/usr/share/zoneinfo/leap-seconds.list`), else
the kernel's figure, else 37 s, as for `anyway phc sys`. The leader's
`currentUtcOffset` is shown in each status line (`leader_utc_offset`);
when it is stated as valid and differs, a note says so and the figure in
use is kept (give `--utc-offset` to take the leader's). A leader on an
arbitrary timescale (`ptpTimescale` clear, `timescale=arb`) says nothing
of UTC: the clock is not steered to it (the status says
`no_reading=arbitrary-timescale`); `--observe` still measures it.

## Observing: `--observe`

```
anyway --interface 192.0.2.10 --domain 0 ptp sys --observe --seconds 600
```

Steers nothing and needs no privilege beyond the PTP ports
(`cap_net_bind_service`: the engine receives on UDP 319 and 320, bound
as PTP requires, and sends its Delay_Reqs from 319). It runs beside
chronyd or anything else that keeps the system clock, which it does not
refuse. Each line gives:

* `system_offset_ns`: the real system clock less the leader's time on
  UTC, however it is kept (by chrony, say): how far that keeps it from
  the PTP leader.
* `offset_ns`, `freq_ppb`, `steps`, `would`: the servo steering a copy
  of the system clock kept in the program (the raw clock, which runs at
  the system clock's oscillator's rate with no adjustment, plus what the
  servo asked), on the real network's noise: what it would do to the
  system clock. `offset_ns` is the copy's offset from the follower's
  fitted time, so it shows how closely the servo holds to that time, not
  the follower's own error.

## The status line

One line each update (each second by default), key=value pairs:

`t` (seconds since the start), `mode` (`steer` or `observe`), `state`
(`starting`, `locking`, `locked`, `holdover`: see
[phc-tools.md](phc-tools.md)), `follower` (`no-leader`,
`locking`, `locked`, `unsure`: it gives a time that may be off, by
`time_error_ns`), `offset_ns` (the servo's: the system clock, or its
copy, less the leader's time on UTC), `system_offset_ns`, `mean_ns` and
`std_ns` (of the last 16 offsets), `freq_ppb`, `asked` or `would` (the
servo's step and frequency), `delay_ns` (the path delay to the leader),
`leader` (the grandmaster's clock identity), `leader_port` (the port
followed), `class` and `accuracy` (its clockClass and clockAccuracy, as
it announces them), `timescale` (`ptp` or `arb`), `leader_utc_offset`,
`utc_offset` and `utc_offset_source` (the figure in use), `readings`,
`traceable` (`time,frequency`, `time`, `frequency` or `no`), `steps`,
`failures`, `passed_over`, `leader_changes` and `no_reading`
(`not-locked`, `untraceable`, `arbitrary-timescale`, `too-far`,
`after-step`, `step-refused`, `after-sleep`), and `time_error_ns` (how far
off the follower's time may be, by the Syncs and the Delay_Reqs; not in it: half
of what one direction always takes longer than the other). Holdover starts after 3 s without
a reading (the follower lost its lock or its leader).

## Is it ready?

`anyway ptp status` ([COMMAND.md](COMMAND.md#anyway-ptp-status)) says what a
running `ptp sys` does, and why it is not ready. A service that needs the time of
day can wait for it:

    anyway ptp status --for time-of-day --wait 300

With software stamps it can take some minutes until the computer's clock is held
closely enough, and on a busy computer it may never be: in our network namespaces
it took 70 to 170 s, and in some runs it had not in 300 s. What it says then is
`time_settling`, and after 300 s `time_not_settled`.

It answers **ready for the time of day** only while all of this holds:

* this program steers (never with `--observe`, never beside another program with
  `--alongside`), and it tells the kernel "synchronised" ([above](#what-the-kernel-is-told)):
  the leader calls its time traceable, on the PTP time scale, and says how far off
  it may be. So a leader followed only by `--untraceable` is never ready;
* TAI less UTC comes from `--utc-offset`, the leap-second file or the kernel, not
  from the 37 built in here, and a figure that the leader marks as valid is the
  same;
* the leader was not 37 s, 36 s or decades off when this program started. That is
  compared once, before the first step, and only if the kernel said then that the
  computer's clock was kept to UTC: afterwards the leader would be compared with
  itself. Each new leader is compared again, before it first sets the clock, if
  the ones before it were right. **A leader that calls itself traceable and is 37 s off is still followed
  at the start**, as the first step has no limit; it is said, and `ready` stays
  no.

If the computer did not know the time itself, as after a start without NTP, the
date is not checked, and that is said: "yes, on the leader's word alone", with how
far its clock was from the leader's time before it was set (`date_not_checked`).
The exit status is 0 then. It is not ready only if the leader was 37 s or 36 s
behind, within half a second: that is no chance, but which of the two is wrong is
not known.

"Ready" says that nothing known speaks against the time. It does not say that it
is right.

What changes is printed on standard error as well, as the notes are; the status
line on standard output is as it was.

## Accuracy to expect

**Not measured yet** on a wire with this program steering. What is known:

* With software timestamps (a card with no PHC, or `--ptp-hardware-timestamps off`)
  the follower's time carries the kernel's receive-stamp error and the
  departure stamps of its Delay_Reqs, taken by the program around the
  send: measured between two processes on loopback, 1 to 3 µs typical,
  rarely 35 µs (`ptp_service`'s module documentation). The fit over 16 s
  of Syncs averages much of the receive noise away, and the path delay
  takes the smallest of the last 16 measurements. The system clock
  should be expected within a few to tens of microseconds of the leader,
  and worse on a USB network adapter or Wi-Fi, where the stamp is taken
  after the adapter's own queueing. These figures are not measured with
  `ptp sys` steering.
* With hardware timestamps the follower's stamps are the card's, brought
  to the raw clock through a reading of both clocks; the reading of the
  system clock against the fit is a bracket of two `clock_gettime` calls
  (tens of ns). Not measured either.
* `--observe` runs are the way to measure it on a given machine before
  steering anything: `system_offset_ns` is the clock as kept now,
  `offset_ns` the servo's hold. Observing follows the same rules for
  which leader the servo would follow; with an untraceable leader give
  `--untraceable` to see what it would do.
* The loopback test's leader is this program's own clock, which serves
  the system clock as read once at its start and then runs on the raw
  clock: the system clock (raw rate plus the kernel's frequency
  adjustment, what chronyd sets) parts from it by that adjustment. On
  the bench laptop, with chronyd's -2.2 ppm set: -25.8 µs about 10 s
  after the leader's start, of which -22.0 µs is that rate and the rest
  within the stamps' error. That is the leader's time, not a measuring error.
* The Delay_Reqs' departures are stamped by the kernel in software
  (`SOF_TIMESTAMPING_TX_SOFTWARE`, as ptp4l -S uses) where the driver
  does it, so the send call's time is not in the path delay. Where it
  does not, the middle of the call is taken, and `anyway ptp` says so and
  how far off that may be ([how-it-works.md](how-it-works.md), "When a
  message left").

The Kalman servo's model of the system clock is the uncompensated
crystal of `anyway phc sys` (`--oscillator`); on a clock that wanders
more than its model, use `--servo pi`. See [phc-tools.md](phc-tools.md)
for the models and how to choose one.
