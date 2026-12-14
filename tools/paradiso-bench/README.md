# paradiso-bench

Two machines on one network test each other, and one report says how it
went: whether they agree on the PTP clock, and whether a stream sent from
each to the other arrives exactly, sample for sample.

One machine listens; the other runs a plan against it. The runner drives
every step over one TCP connection (the control channel), measures its
own side, collects the other side's figures, and prints the report. The
listener prints the same report when the run ends.

It uses the `paradiso` library directly: no sound card, no PipeWire, no
Core Audio, so it does not need a screen unlocked or a card installed.
Linux and macOS.

**State: run only on loopback so far** (both roles in one process, through
the library's PTP test hook; see "Tests" below). Not yet run between two
machines, nor against a network with a real PTP grandmaster.

## Running it

Build it (`cargo build --release -p paradiso-bench`), then, with
documentation addresses standing for the two machines' wired addresses:

On machine B (192.0.2.20):

    paradiso-bench listen --interface 192.0.2.20

On machine A (192.0.2.10):

    paradiso-bench run --interface 192.0.2.10 --peer 192.0.2.20 --plan quick --report

`run` exits with status 0 only when every step passed (1 otherwise, 2 if
the report file could not be written). `listen` serves one peer at a time
until Ctrl-C; with `--once` it ends after one session, with status 0 only
if that session's report passed.

    paradiso-bench listen --interface <ADDR> [--port N] [--token T] [--allow-serve] [--once]
    paradiso-bench run --interface <ADDR> --peer <ADDR[:PORT]> [--plan quick|standard|soak]
                       [--report [FILE]] [--token T] [--allow-serve]
                       [--stream-seconds N] [--soak-minutes N]

`--interface` is required on both sides: the address of the interface on
the network to test. Nothing is guessed.

### Plans

| Plan | Steps |
|---|---|
| `quick` (default) | hello, ptp, a stream A->B then B->A, 30 s each, 2 channels |
| `standard` | hello, ptp, 10 min each way at 2 channels, then 2 min each way at 8 |
| `soak` | `standard`, then 60 min each way at 2 channels (`--soak-minutes`, at most 1440) |

`--stream-seconds N` runs each stream of `quick` and `standard` for N
seconds instead (1 to 86,400). A stream of a minute or more prints a
progress line each minute. A failed stream does not stop the plan; a
hello or ptp step that does not pass, or any step that stops, does: the
steps after it are reported NOT RUN.

## The steps and their figures

A is the machine that runs the plan, B the one that listens.

### hello

Each side's protocol version, system, `paradiso-bench` version, the link
kind of its interface (`net::link_kind`: wired, wireless, absent or
unknown) and whether it may serve PTP. Passes once both have answered; a
link that is not known to be wired is a warning (loopback, tunnels, VPNs
and virtual devices read unknown).

A peer of another protocol version is refused with a message saying so:
run the same build on both machines.

### ptp

Both sides start a PTP clock on domain 0 and wait up to 30 s for it to
lock. PASS when both are locked to the same grandmaster on the same
domain; FAIL when they follow different grandmasters; STOPPED when either
heard no master (or its clock could not start), and then nothing after it
runs.

For each side: locked, role (follower, master, listening), grandmaster
identity, domain, path delay (us), jitter (us), drift (ppm), time to lock
(s, measured to about 0.1 s from the clock's start: the runner polls), and
whether arrivals are stamped by the kernel.

**Agreement.** After both lock and a 2 s settle, A stamps its PTP time
`t1` and sends it, B answers with its PTP time `t2`, A stamps `t3` when
the answer is back; 20 exchanges, 50 ms apart. From the one with the
shortest round trip, B's time less A's is `t2 - (t1 + t3) / 2`, and the
true difference is within half that round trip of it, however the trip
divides between the two ways. The report gives "A's and B's PTP times
agree within X us", X being the measured difference plus that bound.
This is bounded by TCP's latency through both machines' stacks (tens of
microseconds on loopback, more on a LAN), so it is a check that the two
clocks agree, not a measure of PTP's precision: the library's own
follower offset is far finer than this exchange can see.

### stream A->B and stream B->A

The sender sends a deterministic test signal as an L24, 48 kHz stream of
1 ms packets to a multicast group, and the receiver gets the stream's
description (group, channel count, seed) over the control channel, so SAP
is not needed to find it (the library still announces it over SAP, as
`paradiso-bench A 3` or `paradiso-bench B 4`, and withdraws it when it
ends).

**The signal.** Each sample's value is a function of the stream's seed (a
random 64-bit number the sender picks), the channel, and the sample's
index on the media clock, which is its RTP timestamp: the SplitMix64
finaliser applied to `channel << 32 | index`, then to that XORed with the
seed; the top 17 bits are the sample, a signed value of -65,536 to 65,535
in 24-bit steps. That is white noise peaking at about -42 dBFS, quiet if
someone routes it to a loudspeaker by mistake. All 24 bits of every
sample are checked. Two positions share a frame by chance about once in
2^34 at 2 channels, and the index repeats only after 2^32 frames (24.8 h)
while a stream is at most 24 h. So the receiver knows what every sample
must be, and can tell:

- **missing** (silence where audio was due: a lost or late packet),
- **shifted** audio (a frame holding the audio of a position up to one
  packet away, sample by sample, or up to 20 packets away, packet by
  packet: a slip, a repeated packet, packets out of order),
- **channels swapped** (this position's audio, in the wrong channels),
- **corrupt** (audio of no position near).

Only the first 10,000 wrong frames are looked into; any more are counted
"not looked into".

**Where it is checked.** The receiver reads what the library's
`ReceiveSession` delivers, 10 ms behind its PTP clock (the link offset
`paradiso receive` uses), the path a player reads, in two ways at once:

- every frame, read with its mark (received or not), is compared with the
  signal: **frames sent** (from the sender's first frame to its last, as
  it reports them), **delivered exactly**, **wrong** (with the kind, the
  most common shift, and the first wrong positions as RTP
  timestamp/channel), and **missing**, split into before the first frame
  received, after the last, and gaps between (count, longest, the first
  few as RTP timestamp/frames). Sent = exact + wrong + missing, frame for
  frame; any difference is reported as frames that could not be placed.
- a `Playout` at the stream's own rate renders the same reads into a sound
  card that is not there, a 5 ms block at a time on the local clock, and
  its `delivery` log counts, as the library's "Counting dropouts" recipe
  says, what a player would have played as silence: before the stream
  began (start-up, not a fault), and after it began, by cause (packets
  missing, packets late, playout jumped, sender restarted); dropouts of
  20 ms or more and the lengths of the first eight; and frames that came
  after they were played.

**Packets**, as the library's `ReceiveCounts` counts them: received, lost,
late (kept), too late to keep, duplicated, out of order, and sender
restarts. And from the sender: packets sent, packets the network would
not take, and stalls (the sender fell more than 100 ms behind, or its
clock stepped, and skipped audio).

**Timing.** *Arrival after the packet's timestamp*: a second socket on
the group stamps each packet's arrival (by the kernel where it can), puts
it on the receiver's PTP clock, and subtracts the PTP time of the packet's
RTP timestamp: smallest, median, 99th percentile and largest, in
microseconds, to 1 us. It includes the 1 ms the packet's audio spans
(a packet leaves once its last frame is due), the sender's lateness, the
network, the receiver's stack, and any disagreement between the two PTP
clocks. *Sender: packet left after its time*: how late each `send_next`
call put its packet out against when it was due, the same four figures.
Memory allocations are not measured.

**PASS** only when: no frame is wrong; no frame is missing (from the
sender's first frame to its last, so a lost first or last packet counts);
a player would have played no silence after the stream began; the two
ends' counts agree (packets sent = received, less duplicates, + lost); the
sender had no failure and no stall; and the receiver saw no sender
restart. This is stricter than "no unexplained silence": a lost packet on
a wired LAN fails the stream, and the report says why (missing frames,
`packets lost`, and the player's silence as "packets missing"). A stream
that stops early (Ctrl-C, the peer gone) is STOPPED with what was
measured until then; wrong audio is still said.

### Reading the result

The text report gives each step's result first (PASS, FAIL, STOPPED or
NOT RUN), then why, then warnings, then the figures with their units.
With `--report [FILE]` the same goes to FILE (default
`paradiso-bench-report.txt`) as `key=value` lines: `format`, `result`,
`plan`, `a`, `b`, then `step.N.key`, `step.N.name`, `step.N.result`,
`step.N.why.M`, `step.N.warning.M`, and one `step.N.<figure>` line per
figure (the figure's key names its unit: `_us`, `_ms`, `_s`, `_ppm`). It
is written readable by its owner only.

**Do not commit or publish reports.** They hold the machines' addresses
and the PTP clock identities of the network's devices, and this
repository is public. `.gitignore` ignores `paradiso-bench-report*.txt`;
a report written under another name is not ignored.

## Safety on a network with real gear

- **PTP follows only, by default** (`Serve::Never`): on a LAN with Dante
  or other AES67 devices the tool never becomes a clock by surprise.
  `--allow-serve`, on each side that should be allowed, lets the library
  serve as a clock of last resort (priority 255/255, which every
  configured clock outranks), on a wired link only, for a LAN with no
  master. There is no option to make it a preferred grandmaster. With no
  master heard in 30 s and serving not allowed, the plan stops at the ptp
  step and says so.
- **What a peer can make the listener do is fixed**: start its PTP clock
  (as its own flags say), stamp its PTP time, receive and check a stream,
  or send the test signal. Streams are 1 to 8 channels, 1 s to 24 h, at
  most one each way at a time and 64 a session, on port 5004 only; a
  group to receive is accepted only in 239.69.0.0/16, and a group to send
  to is never asked: the sender picks it, at random in 239.69.192.0 to
  239.69.254.254. There is no way to make it run a command, read a file,
  or send anywhere else. The runner holds the listener to the same groups.
- **One peer at a time**, on the given address only (never 0.0.0.0);
  another that connects while a session runs is refused at once.
- **Every line is parsed strictly** and capped at 4,096 bytes with its
  newline (at most 96 fields, text at most 400 bytes, a token at most 64):
  an unknown message or field, a field given twice, a value out of range,
  bad UTF-8 or any byte that is not printable ASCII ends the session with
  an error. Requests are answered at once.
- **Timeouts on every read**: the listener waits 5 s for a new peer's
  HELLO and 15 s for each request after it (the runner asks at least once
  a second while a step runs); the runner waits 5 s for each reply and
  5 s to connect; writes give up after 5 s. A receiver not told where its
  stream ended within 30 s of its planned length stops.
- **Ctrl-C** on either side stops both: streams stop and are withdrawn,
  the other side is told (the runner says goodbye, the listener answers
  the next request with ABORT), or, if it cannot be, times out within the
  bounds above. A second Ctrl-C leaves at once.
- **`--token`**: when the listener has one, the runner must give the same
  (compared in constant time), or it is refused. It is sent in the clear,
  and is visible in the process list: it keeps out a mistaken connection,
  not an attacker.

The control channel is **plain TCP, for a trusted LAN only**: it is not
encrypted or authenticated beyond the token.

A collision of the random group with a device's own stream is unlikely
but possible; the receiver would then count packets from another sender
(a warning) or wrong audio.

## Firewalls and privileges

Open on both machines (inbound):

- TCP 47067 (`--port`), on the listener only: the control channel;
- UDP 5004: the streams (multicast to 239.69.x.y);
- UDP 319 and 320: PTP.

With firewalld also allow IGMP (`sudo firewall-cmd --add-protocol=igmp`),
or the network may stop sending a stream a minute or so after it starts;
see [docs/hardware-testing.md](../../docs/hardware-testing.md).

PTP's ports are below 1024. **On Linux** the binary needs leave to use
them, given again after every build, and optionally real-time scheduling
(without it the report warns that the sender's timing is looser):

    sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/paradiso-bench

Without it the ptp step stops with the library's error naming the ports.
**On macOS** no privilege is asked for these ports, as for `paradiso`
(per docs/hardware-testing.md; UNVERIFIED with this tool).

## Tests

    cargo test -p paradiso-bench
    PARADISO_PTP_TESTS=1 cargo test -p paradiso-bench --features test-hooks --test loopback -- --ignored --nocapture

The unit tests cover the signal and its check (a one-sample slip, swapped
channels, a repeated packet, packets out of order, a lost packet and a
flipped bit, each found and named), the control channel's messages (round
trips, and 58 hostile lines, each refused without a panic and ending a
session), the plans, the PASS rules, and the report's text and file.

The loopback tests run both roles in one process: PTP through the
library's test hook (loopback only, high ports, multicast time to live
0, both sides allowed to serve so one becomes the clock of last resort),
streams pinned to 127.0.0.1. A shortened `quick` plan (3 s a stream)
passes with every frame exact; with one packet in 500 dropped on the
sender's side (by the library's test-only `drop_next_packet_for_tests`,
as if the network lost it) it fails, the loss counted and each lost
millisecond named; with one bit of one sample flipped it fails with that
frame named corrupt; and Ctrl-C on either side stops both with what was
measured. CI runs them in its loopback PTP step.
