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

**State:** run on loopback (both roles in one process, through the
library's PTP test hook; see "Tests" below), and its standard plan
between one Linux laptop and one Mac over a wired link, every step
passing. Not yet run on other systems or networks.

## Running it

Build it (`cargo build --release -p paradiso-bench`), then, with
documentation addresses standing for the two machines' wired addresses:

On machine B (192.0.2.20):

    paradiso-bench listen --interface 192.0.2.20

On machine A (192.0.2.10):

    paradiso-bench run --interface 192.0.2.10 --peer 192.0.2.20 --plan quick --report

`run` exits with status 0 only when every step passed (1 otherwise,
INVALID included; 2 if
the report file could not be written or an option is refused). `listen`
serves one peer at a time until Ctrl-C, waiting 5 s after each session
before it takes the next; with `--once` it ends after one session, with
status 0 only if this side's own view of it passed: its clock locked, at
least one stream received and checked to its end with every frame exact,
at least one sent to its end without a failure, and no stream that did
not. It never takes the peer's report for its verdict (it only prints
it).

    paradiso-bench listen --interface <ADDR> [--port N] [--token T] [--allow-serve] [--once]
                          [--max-session MINUTES] [--allow-any-peer]
    paradiso-bench run --interface <ADDR> --peer <ADDR[:PORT]> [--plan quick|standard|soak]
                       [--report [FILE]] [--token T] [--allow-serve]
                       [--stream-seconds N] [--soak-minutes N] [--allow-any-peer]

`--interface` is required on both sides: the address of the interface on
the network to test. Nothing is guessed. Each side talks only to a peer on
that address's own subnet (from the interface's mask): the listener
refuses a connection from elsewhere, and `run` refuses a `--peer`
elsewhere before connecting. If the mask cannot be read, each refuses to
start unless given `--allow-any-peer`.

### Plans

| Plan | Steps |
|---|---|
| `quick` (default) | hello, ptp, a stream A->B then B->A, 30 s each, 2 channels |
| `standard` | hello, ptp, 10 min each way at 2 channels, then 2 min each way at 8 |
| `soak` | `standard`, then 60 min each way at 2 channels (`--soak-minutes`, at most 1440) |

`--stream-seconds N` runs each stream of `quick` and `standard` for N
seconds instead (1 to 86,400). A listener without `--token` takes streams
of at most 15 min and sessions of at most 60 min, so `soak`, and any plan
with a longer stream or a longer whole, needs the same `--token` on both
sides (and, beyond 25 h in all, a listener `--max-session` long enough):
`run` says so before it starts anything, and again after HELLO if the
listener's own limits (it states them in its WELCOME) are shorter than
the plan, rather than failing midway. A stream of a minute or more prints a
progress line each minute. A failed or INVALID stream does not stop the
plan; a hello or ptp step that does not pass, or any step that stops,
does: the steps after it are reported NOT RUN.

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

Also for each side, from the library's receiving threads, so that "nothing
arrived" can be told from "arrived and was refused": messages received (at
rest, the sum of those discarded off-link by the arrival-interface check,
set aside during a sleep, unreadable, for another domain, not for this kind
of clock, and accepted); accepted Announces of other clocks, Syncs,
Follow_Ups and Delay_Resps; own Announces heard back; the interface index
of the last arrival beside the one expected; the follower's lock state,
Syncs measured, and whether it holds a master and its Announce; and the
last refusal's reason. The listener logs a line when its PTP starts (address,
interface index and name, bind and join) and prints its own figures at the
session's end. The wire protocol is version 5: run the same build on both
machines.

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
follower offset is far finer than this exchange can see. Hence a gross
rule: the step FAILS when the two times are provably more than 1 ms apart
(the measured difference less its bound exceeds 1 ms), and warns when the
bound itself is over 1 ms (the exchange too coarse to tell).

**PTP events.** Each step that runs with the clocks (ptp, and every
stream) reports what each side's clock did meanwhile, from the library's
`PtpService::events`: how many times it took over (served), followed a
master, locked (more than once: the lock was regained), lost its master,
slewed, stepped (with the largest step, in us), or stopped serving, and
any events it could not read in time. During a stream, a lost master, a
step, a slew, or a change of who serves is also a warning. In the ptp
step, following and locking are what is expected.

**A machine that slept.** Each step also gives, on a line of its own,
how many times each side's clock resumed after the machine slept (the
library's `PtpEvent::Resumed`, with the longest sleep), and a stream the
sender's own count (`SendSession::resumes`, and the packets it held back,
`SendSession::held`). The receiving side gives too the packets that fell
in a gap while its machine slept (`ReceiveCounts::slept`, counted apart
from lost, so the two ends' packet counts still agree) and the silence a
player held after the sleep until the stream was checked against its
clock again (`SilenceCause::Sleep`, not counted with the other silence).
Any of them above 0 makes the step **INVALID**, not FAIL: what it
measured is the sleep, not the network. The reason
says which side slept and for how long; run the step again with sleep
prevented (see "Before a run"). The whole report is then INVALID unless
another step failed. A listener's own verdict (`--once`) is not a pass
if its machine slept while its clock ran, by the library's count, whether
or not the peer asked. Stream lengths and the listener's session limits
are counted in this machine's awake time (Paradiso's local clock, and
Rust's `Instant`, stop during a sleep); a sleep is reported as above
rather than counted.

### stream A->B and stream B->A

The sender sends a deterministic test signal as an L24, 48 kHz stream of
1 ms packets to a multicast group, and the receiver gets the stream's
description (group, channel count, seed) over the control channel, so SAP
is not needed to find it (the library still announces it over SAP, as
`paradiso-bench A 3` or `paradiso-bench B 4`, and withdraws it when it
ends).

**The group.** The sender picks it, at random, in 239.69.192.1 to
239.69.254.254, and tells the receiver; a receiver (either side) refuses
any group outside that range. Both commands listen to SAP on their
interface from the moment they start (listening only: nothing is sent
but the streams' own announcements), and a sender never picks a group it
has heard announced (on any port), nor one the other side says it heard:
before each stream the two exchange the groups they heard (at most 256
from a peer in a session, each checked to be in 239.0.0.0/8). The first
stream does not start until both have listened for 35 s, as SAP
announcements can be 30 s apart; `run` prints that it is waiting, and
why. A stream that announces itself only by other means (RAVENNA's
multicast DNS, or set by hand on a device and never announced) is not
heard, and its group could still be picked: a collision with one remains
possible, if unlikely.

**Only the peer's packets.** The receiver takes packets from the peer's
address only (the library's `ReceiveSession::start_from`, and the same
filter on the arrival-timing socket): a packet from any other address on
the group is left out before anything is checked, timed or counted, and
shows only as **foreign packets ignored**.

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
  missing, packets late, playout jumped, sender restarted, held for the
  stream's description), and apart from those, after this machine slept;
  dropouts of
  20 ms or more and the lengths of the first eight; and frames that came
  after they were played.

**Packets**, as the library's `ReceiveCounts` counts them: received, lost,
late (kept), too late to keep, duplicated, out of order, and sender
restarts; missed while this machine slept (not lost); and the foreign packets left out. And from the sender: packets sent, packets the network would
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
ends' counts agree (packets sent = received, less duplicates, + lost +
slept); the
sender had no failure and no stall; and the receiver saw no sender
restart. This is stricter than "no unexplained silence": a lost packet on
a wired LAN fails the stream, and the report says why (missing frames,
`packets lost`, and the player's silence as "packets missing"). A stream
that stops early (Ctrl-C, the peer gone) is STOPPED with what was
measured until then; wrong audio is still said.

### Reading the result

The text report gives each step's result first (PASS, FAIL, INVALID,
STOPPED or NOT RUN), then why, then warnings, then the figures with their units.
With `--report [FILE]` the same goes to FILE (default
`paradiso-bench-report.txt`) as `key=value` lines: `format`, `result`,
`plan`, `a`, `b`, then `step.N.key`, `step.N.name`, `step.N.result`,
`step.N.why.M`, `step.N.warning.M`, and one `step.N.<figure>` line per
figure (the figure's key names its unit: `_us`, `_ms`, `_s`, `_ppm`).

The file is written readable by its owner only, and never through a
link: a new file is created exclusively (`O_CREAT|O_EXCL`) with mode
0600; if the name exists, it is opened without following a symbolic link
(`O_NOFOLLOW`, and non-blocking, so a FIFO cannot hold it up) and used
only if it is a regular file owned by the user running `run`, which is
then emptied and set to 0600 before the report is written. A link, a
directory, a FIFO, a device or another user's file is refused (exit
status 2), and nothing is written.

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
  send the test signal, and exchange the groups heard over SAP (at most
  256 from a peer in a session). Streams are 1 to 8 channels, at most one
  each way at a time and 64 a session, on port 5004 only. A group to
  receive is accepted only in 239.69.192.1 to 239.69.254.254 (where the
  sender picks), and a group to send to is never asked: the listener
  picks it there itself. There is no way to make it run a command, read a
  file, or send anywhere else. The runner holds the listener to the same
  groups.
- **Time is bounded on the listener's own clock.** Without `--token`, a
  stream is at most 15 min and a session at most 60 min from its
  connection (`--max-session` may only lower that). With a token, a
  stream is at most 24 h and a session 25 h unless `--max-session`
  (1 to 3,000 minutes) says otherwise. The peer cannot change these:
  nothing it sends, keep-alives included, makes a session longer. At its
  limit the session ends with a stated reason (ABORT), its streams
  stopped and withdrawn. After each session the listener waits 5 s
  before it takes the next (a peer that connects meanwhile is told so).
  Without a token, a peer can simply connect again after each pause: the
  caps bound each session, not the total time a peer can keep the
  listener busy. Give the listener a `--token` (or stop it) when that
  matters.
- **One peer at a time, from this subnet**, on the given address only
  (never 0.0.0.0): a peer whose address is not on the `--interface`
  address's subnet is refused (unless `--allow-any-peer`), and another
  that connects while a session runs is refused at once.
- **Only the peer's packets are taken** by a receiver (see "Only the
  peer's packets" above): a stream that someone else sends to the group
  is counted and left out.
- **Every line is parsed strictly** and capped at 4,096 bytes with its
  newline (at most 96 fields, text at most 400 bytes, a token at most 64,
  at most 32 groups heard): an unknown message or field, a field given
  twice, a value out of range, bad UTF-8 or any byte that is not
  printable ASCII ends the session with an error. Requests are answered
  promptly: most at once, a RECV in up to 3 s (the receiver starts first,
  so the sender cannot begin before it).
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

A collision of the chosen group with a device's stream that is not
announced over SAP is unlikely but possible (see "The group"); the
receiver would then count that device's packets as foreign and leave
them out, but both streams would share the group on the network.

## Firewalls and privileges

Open on both machines (inbound):

- TCP 47067 (`--port`), on the listener only: the control channel;
- UDP 5004: the streams (multicast to 239.69.x.y);
- UDP 319 and 320: PTP;
- UDP 9875: SAP announcements, listened to (multicast 239.255.255.255).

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

## Before a run

Do not share either machine with heavy work while it runs. The PASS
rule is strict (any frame late or missing fails a stream), and a sender
without real-time scheduling is at the mercy of the rest of the machine:
on loopback, a busy sender once left a packet 7.5 ms late and failed a
stream that had nothing wrong with the network.

Keep both machines from sleeping for the whole run. A machine that
sleeps stalls every clock on it, and on waking it restarts what it powers
over USB (a USB network adapter, or a sender powered from it), so the
run fails in ways that say nothing about the network. On Linux, run the
command under `systemd-inhibit`:

    systemd-inhibit --what=sleep:idle paradiso-bench listen --interface 192.0.2.20 --token ...

On macOS, under `caffeinate -i`:

    caffeinate -i paradiso-bench run --interface 192.0.2.10 --peer 192.0.2.20 --plan soak --token ...

## Tests

    cargo test -p paradiso-bench
    PARADISO_PTP_TESTS=1 cargo test -p paradiso-bench --features test-hooks --test loopback -- --ignored --nocapture --test-threads=1

The unit tests cover the signal and its check (a one-sample slip, swapped
channels, a repeated packet, packets out of order, a lost packet and a
flipped bit, each found and named), the control channel's messages (round
trips, and 72 hostile lines, each refused without a panic and ending a
session), hostile peers on loopback TCP (one that keeps talking past the
session limit, one off the subnet, one during the pause between
sessions, streams too long without a token, too many groups heard), the
choice of a group never heard, the plans, the PASS rules, the PTP events,
the report's text, and the report file's rules (links, FIFOs, a
directory refused).

The loopback tests run both roles in one process: PTP through the
library's test hook (loopback only, high ports, multicast time to live
0; the listener allowed to serve, so it becomes the clock of last
resort, and the runner following it), streams pinned to 127.0.0.1, SAP
listened to on 127.0.0.1, the first stream waiting for it. A shortened
`quick` plan (3 s a stream) passes with every frame exact; with one
packet in 500 dropped on the sender's side (by the library's test-only
`drop_next_packet_for_tests`, as if the network lost it) it fails, the
loss counted and each lost millisecond named; with one bit of one sample
flipped it fails with that frame named corrupt; with a second sender on
the group from 127.0.0.2 it passes, its packets counted as foreign and
left out; and Ctrl-C on either side stops both with what was measured.
They are timed to the millisecond, so they run one at a time; on a busy
machine they can fail for lateness that is the machine's. CI runs them
in its loopback PTP step.
