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
`anyway ptp`. `--grandmaster` and `--priority1` are refused.

Steering needs `CAP_SYS_TIME` (root, or `setcap cap_sys_time`), and PTP's
ports 319 and 320 need `cap_net_bind_service`:

```
sudo setcap cap_net_bind_service,cap_sys_time+ep "$(command -v anyway)"
```

It refuses to steer while chronyd, ntpd, systemd-timesyncd, phc2sys,
timemaster, `anyway phc sys` or another `anyway ptp sys` runs (two
programs steering one clock fight each other); `--alongside` runs it
anyway. This is the check `anyway phc sys` makes, shared. To hand the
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
(`starting`, `locking`, `locked`, `holdover`), `follower` (`no-leader`,
`locking`, `locked`), `offset_ns` (the servo's: the system clock, or its
copy, less the leader's time on UTC), `system_offset_ns`, `mean_ns` and
`std_ns` (of the last 16 offsets), `freq_ppb`, `asked` or `would` (the
servo's step and frequency), `delay_ns` (the path delay to the master),
`leader` (the grandmaster's clock identity), `master` (the port
followed), `class` and `accuracy` (its clockClass and clockAccuracy, as
it announces them), `timescale` (`ptp` or `arb`), `leader_utc_offset`,
`utc_offset` and `utc_offset_source` (the figure in use), `readings`,
`steps`, `failures` and `no_reading`. Holdover starts after 3 s without
a reading (the follower lost its lock or its leader).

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
  `offset_ns` the servo's hold.

The Kalman servo's model of the system clock is the uncompensated
crystal of `anyway phc sys` (`--oscillator`); on a clock that wanders
more than its model, use `--servo pi`. See [phc-tools.md](phc-tools.md)
for the models and how to choose one.
