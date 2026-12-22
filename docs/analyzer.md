<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The stream analyzer

`anyway analyze <capture>` reads a capture file (pcap or pcapng, from
tcpdump or Wireshark) and reports on the AES67 and SMPTE ST 2110-30/-31
audio streams and the PTP in it: figures, and a verdict for each check
with the clause of the standard it is held against. It reads the file
only; nothing is sent or received.

New, and alpha: the report may change. What is measured and how, and the
table of every check with its clause, are in
the library's
[design document](https://github.com/Anyway-Audio/anyway-base/blob/main/docs/design/analyzer.md). The library behind the command is the
crate `anyway-analyzer`, in Anyway Base
(https://github.com/Anyway-Audio/anyway-base), where Anyway Route takes
it from too.

## Making a capture

Capture on a machine that receives the streams (or on a switch port that
mirrors them), with nanosecond times, PTP and SAP included:

```sh
sudo tcpdump -i eth0 --time-stamp-precision=nano -w studio.pcap \
    'udp and (port 319 or port 320 or port 9875 or portrange 5004-5010)'
```

- Leave PTP (ports 319 and 320) in. With a leader's Syncs in the file the
  analyzer needs to know nothing about the capturing machine's clock;
  with its Delay_Req and Delay_Resp too, it takes the path delay out.
- Leave SAP (port 9875) in and capture for 35 s or more: devices announce
  about every 30 s, and an announced stream is then checked against its
  description without one being given.
- The capturing machine must have joined the streams' multicast groups
  (be receiving them), or the switch will not send them to it.
- To see both legs of an ST 2022-7 stream, capture both networks in one
  file (`-i any` on a machine on both).
- A capture taken on the sending machine sees packets before its network
  card sends them: timing figures are then the sender's software, not the
  wire's.

Ten seconds is enough for every check but two: the Sync rate against the
stated rate needs 10 s of Syncs, and leader thrashing is three changes in
ten minutes.

## Running it

```sh
anyway analyze studio.pcap                 # the text report
anyway analyze --json studio.pcap          # one JSON object
anyway analyze --sdp mic1.sdp studio.pcap  # hold a stream against this description
```

| Flag | Default | What it does |
|---|---|---|
| `--json` | off | Prints the report as one JSON object on one line (the library's `Report`, `schema` 1). |
| `--sdp <FILE>` | none | A session description to hold the streams against; may be given more than once. It stands over an announcement of the same destination in the capture. An SDP file that does not read, or describes no audio stream, is an error. |
| `--capture-clock unknown\|utc\|ptp` | `unknown` | What the capture's timestamps are, used only when the capture holds no PTP Sync: `utc` for a machine whose clock is kept by NTP or PTP (PTP time is taken as 37 s ahead), `ptp` for a capture stamped by a PTP hardware clock. |
| `--utc-offset <SECONDS>` | 37 | PTP time less UTC, with `--capture-clock utc`. |
| `--domain <N>` | the domain with the most Syncs | The PTP domain to hold RTP timestamps against, for streams whose description names none. |
| `--strict` | off | Exit with a status that says the worst verdict: the table below. |

| Status | With `--strict` |
|---|---|
| 0 | Nothing warned or failed. With `--live`: and at least one whole window was judged. |
| 3 | The worst verdict is WARN. |
| 4 | A verdict is FAIL. With `--live`: also when the stream stopped (no packet for 1 s), or a window had no packet. |
| 5 | With `--live`: nothing was judged, which is not a pass and not a warning: the run was shorter than a window, or this program fell behind in every window ("not judged"). |

Exit status: 0 when the report was printed (whatever it says, without
`--strict`); 1 when the capture or an SDP file could not be read, with
`error: <file>: <reason>`.

A capture that breaks off part way (a copy cut short, a capture still
being written) is reported as far as it goes: the report's first lines
say so, `capture.cut_short` is true in JSON, and a warning goes to
standard error. Only a file that breaks off before its first whole
frame is an error.

## A stream as it arrives: `--live`

```sh
anyway analyze --live mic1.sdp              # the stream this description names
anyway analyze --live "Mic 1"               # a stream by its name, as `anyway discover` shows it
anyway analyze --live --json --seconds 60 mic1.sdp
```

`--live` joins one stream as a receiver does and measures its packets as
they come. It needs no capture and no privilege: it opens a socket and
joins the group (on the interface `--interface` names; that join is all
it sends). It plays nothing.

It reports in windows (`--window <SECONDS>`, 10 unless set, 2 at least).
At each whole window it prints one line (text) or the whole rolling
report as one JSON object on one line (`--json`: the library's
`LiveReport`); when it ends (Ctrl-C, or `--seconds <N>`) it prints the
report once more: the totals since the start, each leg, what it could
not see, and the last whole window judged as the report of a capture. A
loss that falls between two windows is counted once, in the later one,
and a packet that comes late across a window's end is not a loss (a
window is judged half a second after it ends).

Windows run on this program's clock, not on the packets': they go on
closing when the stream stops. What was not seen is never a pass:

- A window's line begins with that window's own word. `not judged`
  means this program fell behind in it (below); it is never the word of
  the window before. In JSON: `last_closed.judged`.
- When no packet has come for 1 s the command says so at once on
  standard error, the leg's verdict (`legs[0].verdict`, `live_arrival`)
  fails, and so does every window in which no packet came or none came
  for more than its last second. The bound of 1 s is this tool's own.
- `--strict` exits 4 when any window failed or the stream has stopped,
  3 when the worst is a warning, and 5 when no whole window was judged
  (the run was shorter than a window, or every window was "not
  judged"): standard error says which. It exits 0 only when at least
  one window was judged and nothing warned or failed. The table of
  statuses is under "Options" above.

What it cannot see this way, which a capture does, and the report says
so each time:

- PTP: no leader, intervals or path delay, and nothing of other hosts'
  PTP. RTP timestamps are held against this machine's clock, and only
  when you say what it is: `--capture-clock utc` on a machine whose
  clock NTP or PTP keeps. Arrival less timestamp then holds that
  clock's own error.
- VLAN tags: a socket does not show them.
- DSCP and the time to live: this command does not ask its socket for
  them. The report says that, and not that the system hides them.
- One leg only. Of a description of two legs (ST 2022-7) the first is
  measured: the second leg, and what the two lose together, are not
  seen. The report, the JSON (`not_seen`) and `--help` say so.
- Every other stream, and packets from other sources to the same group.
- Arrival times are the kernel's stamp on the socket where the system
  gives one (Linux, macOS), which is later than a capture's by the
  network stack's own delay; elsewhere they are taken when the program
  reads the packet, and the report says the timing figures hold the
  program's own scheduling.

If this program falls behind (a machine short of time), the records it
could not take are counted and the window they fell in is not judged: it
never reports its own lateness as the stream's loss.

No packet at all within `--seconds` is an error (status 1).

## Reading the report

```text
Capture: 2034 frames over 1.999 s; 2034 UDP datagrams (2000 RTP, 34 PTP, 0 SAP, 0 other)
Worst verdict: WARN

stream 192.0.2.10 -> 239.69.1.1:5004 "Mic 1"
  SSRC 0x12345678, 2000 packets over 1.999 s, payload type 97, payload 288 bytes
  described (sap): L24/48000/2, 48 frames a packet, ts-refclk ptp=IEEE1588-2008:02-00-00-FF-FE-00-00-01:110, mediaclk direct=0
  wire: 48 frames a packet, rate 48000 Hz (timestamps advance at 48000.0 Hz), packet time 1.000 ms
  sequence: 0 lost of 2000 expected, 0 reordered, 0 duplicate, 0 gap(s), longest 0, 0 restart(s)
  packet interval: min 912.0 µs, mean 1.000 ms, max 1.094 ms, deviation 11.5 µs
  TS-DF: max 91.7 µs, mean 91.7 µs over 1 period(s) of 1 s
  ...
  [pass] sender_timing: TS-DF at most 91.7 µs (0.09 packet times) ...
         (AES67-2023 7.5; EBU Tech 3337 3.1; SMPTE RP 2110-25:2023 4.11.1)
```

Each stream (one sender's packets to one address and port) has its
figures, then its verdicts. Each PTP domain has its leader, its ports and
its verdicts. A verdict line is `[level] check: what was measured`, and
under it the clauses. Where no standard gives a number and the bound is
this tool's own choice, the line says so: `(RFC 3550 A.3; RFC 3550 A.1;
this tool's own bound)`, and `own_bound` is true in JSON. Such a verdict
is this tool's opinion, not a standard's.

| Level | Means |
|---|---|
| `pass` | A requirement is met. |
| `info` | A fact no clause bounds: a guess, a class, a figure. |
| `WARN` | A recommendation ("should") is not met, or something is unusual. |
| `FAIL` | A requirement ("shall") is not met, or packets were lost. |
| `n/a` | Not measured; the line says what was missing. |

The figures of a stream:

- **sequence**: lost packets never came; reordered ones came after a
  later packet. A long run of lost packets is told from a restarted
  sender by the RTP timestamps and the time that passed: a sender that
  went on counting lost packets, one that began again restarted.
- **runs**: where the sender restarted or the capture's clock stepped,
  the stream is measured as separate runs, and the timing figures and
  the measured rate never span the break. `continuity` says how many
  breaks there were.
- **packet interval**: the time from each packet to the next, as
  captured. The JSON report has it as a histogram too
  (`interval_histogram`).
- **TS-DF** (time-stamped delay factor, EBU Tech 3337): for each second,
  how far apart the earliest and the latest packet were against their
  RTP timestamps: the buffer that second needed. Its largest value is
  what `sender_timing` holds against AES67's bounds: within 1 packet time
  is "strict", within 17 packet times or 17 ms (the smaller) is "loose",
  and beyond that fails. Under one whole second of capture it is not
  passed, only reported.
- **arrival less RTP timestamp**: how long after the moment its
  timestamp names each packet arrived, on PTP time. A sender whose
  timestamps are the sampling instants shows its own delay plus the
  network's here: a packet time or two. Thousands of seconds, or a
  negative figure, mean the timestamps are not taken from the PTP time
  the capture holds (or the description's `mediaclk` offset is not the
  one in use).
- **DSCP, TTL, VLAN**: as the packets were at the capture point. A
  switch may rewrite DSCP, and a capture often has no VLAN tag even on a
  tagged network (the card strips it).

Of a description, each field is checked against the wire: payload type,
packet time, sampling rate (measured from the timestamps), channels (from
the payload length), `ts-refclk` (against the grandmaster the capture's
PTP announces), `mediaclk`, the source filter and the TTL.

Two streams with the same SSRC that carry the same packets (the same
sequence numbers, timestamps and payloads) are taken as the two legs of
an ST 2022-7 stream: the report gives the skew between them and whether
any packet came on neither. Streams that only share an SSRC are not
paired.

Of PTP: who leads each domain and what it announces of itself, a guess
at the profile, whether Announce and Sync come at the rate they state,
changes of leader, steps of the leader's time, a port identity used from
two addresses, unanswered Delay_Reqs, and the capture clock's offset
from the leader's time.

## What to do about a FAIL

| Check | What it found | What to do |
|---|---|---|
| `sequence` | Packets never arrived. | Look at where: the report gives the gaps and the longest. Check the capture itself first (`tcpdump` prints "packets dropped by kernel"; capture with a larger buffer, `-B 16384`). Then the network: a port's error and discard counters, a link running at a lower speed, IGMP snooping with no querier (a stream that stops after a few minutes), Wi-Fi in the path. |
| `sender_timing` | Packets came more than 17 packet times or 17 ms away from when their timestamps say. | Capture next to the sender (a mirror port on its switch) to tell the sender from the network. If it fails there too it is the sender: its load, its packet scheduling, power saving. If only far away: QoS (the DSCP verdict), a congested or slow link. A software capture on a busy machine can make this itself: see below. |
| `datagram_size` | A packet over 1440 bytes of RTP payload, 1460 of UDP, or the description's `MAXUDP`. | Lower the sender's channel count or packet time, or give the stream fewer channels each. Many receivers drop or cannot take such packets. |
| `sdp_payload_type`, `sdp_packet_time`, `sdp_channels`, `sdp_sample_rate` | The packets are not what the description says. | The description is out of date or belongs to another stream: fetch it again from the sender (SAP, RTSP, its web page) and give it with `--sdp`. If it is current, the sender describes itself wrongly; a receiver that trusts the description will play noise or nothing. |
| `sdp_ts_refclk` | The description has no `a=ts-refclk` line. | Receivers cannot know which clock the timestamps follow. Set the sender to AES67 or ST 2110 mode, where the line is required. |
| `sdp_mediaclk` | The description has no `a=mediaclk` line. | As above: set the sender's AES67 or ST 2110 mode. |
| `st2022_7_skew` | One leg runs more than 450 ms behind the other. | No receiver class takes that. Look for a leg routed the long way round or buffered by a device in its path. |
| `st2022_7_recovery` | A packet was missing on both legs, so no receiver could recover it. | The two legs share a fault: a common switch, cable or the sender itself. Check each leg's `sequence` figures for when. |
| `ptp_announce_interval`, `ptp_sync_interval` | The leader sends at a rate other than the one it states, or unevenly. | Check the leader's profile settings; a switch acting as a boundary clock that is overloaded also does this. Followers time out or steer badly on it. |
| `ptp_leader_changes` | The leader changed 3 times within 10 minutes. | Two clocks of near equal quality are trading places, or the leader's link flaps. Give the intended grandmaster a clearly better priority1, and check its link. |
| `ptp_master_contested` | One port identity is used from two addresses. | Two devices have the same clock identity (a cloned image or a duplicated MAC address). Find them by the addresses the report lists and change one. |

A `n/a` is not a pass: the line says what the capture lacked.

## What the figures can and cannot say

- **They are the capture point's.** Jitter is the sender's plus the
  network's up to where the capture was taken, plus the capturing
  machine's own: a software capture stamps packets when the kernel sees
  them, tens of microseconds late and sometimes much more on a busy
  machine. A `sender_timing` warning from a laptop's capture is not yet a
  finding about the sender. A capture with hardware timestamps (a card
  that has them, `tcpdump -j adapter_unsynced` or a capture appliance)
  removes the capturing machine from the figure. Not yet tried here with
  such a capture.
- **The PTP offset is one figure for the whole capture**, from the least
  delayed Sync (and Delay_Req): a capture clock that drifts against PTP
  smears "arrival less RTP timestamp" by its drift over the capture.
- **A step of the leader's time and a step of the capture clock read the
  same** in `ptp_time_steps`. A step of the capture clock also ends a
  run of each stream (`continuity`), so it does not count against the
  sender's timing.
- **The profile is a guess** from the domain number and three intervals;
  several profiles share values.
- **With no description** the sampling rate is the nearest usual rate to
  what the timestamps show, and the channel count is not known (the
  report lists what the payload length would hold as L16, L24 or AM824).

## Not read

Fragments of IP packets (counted); PTP sent directly over Ethernet
(counted as not IP); RTCP; the audio itself; SRTP payloads (the stream
is still timed and counted). Descriptions are read from SAP and from
`--sdp`, not from RTSP or HTTP exchanges in the capture. The list of what
is planned is in the design document.

## Limits

Up to 4096 flows are followed at once. When all are taken, the oldest
that has shown no stream makes room for a new one, then a stream that
has been silent for 10 s, and the report says how many were dropped.
At most 256 streams are reported one by one, those with the most
packets; a report that leaves a stream out says how many, and its worst
verdict is a warning at least, never a pass. 4096 descriptions are kept; the report says how
many were left out for want of room, and how many (given or announced)
did not read as SDP. A stream whose description was left out is
reported as having none. The capture is read a block at a time, so its
size is not bound by memory. Text from the network is printed with
control characters replaced.

Capture files: pcap and pcapng. A pcapng file whose time resolution is
finer than 10^-9 s or 2^-29 s is refused with a message that says so
(the reader this uses cannot take it); write it again with nanosecond
resolution (`editcap`).

## From a program

```rust
use anyway_analyzer::{analyze_capture, Level, Options};

fn worst(capture_file: &[u8]) -> Result<Level, Box<dyn std::error::Error>> {
    let report = analyze_capture(capture_file, &[], Options::default())?;
    Ok(report.worst)
}
```

A receiver built on `anyway-stream` measures a stream it is receiving
with the feature `analyzer`: `ReceiveSession::analyzer_tap(records)`
gives the reading end of a tap that the receiving thread writes a
record of every packet into (no lock, no allocation; a full tap drops
the record and counts it), and `anyway_analyzer::live::LiveAnalyzer`
turns the records into the rolling report (`poll(now)` a few times a
second, on any clock that only runs forward). Anyway Route does this
for each stream it receives.

What the tap costs the receiving thread, a packet: with no tap, one
load. With a tap that is read: the RTP header read a second time, the
record's 8 stores, and, on a session of two or more legs, a hash of the
whole payload (FNV-1a), which is most of the cost. Measured on an
x86-64 desktop that was busy with other work, release build
(`what_a_record_costs` in `crates/anyway-stream/src/analyzer_tap.rs`):
25 ns a packet on one leg with 288 bytes of payload and 36 ns with
1440; on two legs 0.4 µs with 288 bytes and 1.8 µs with 1440 (a review
on another machine measured 1.2 µs for 1440). When the reader is
dropped the receiving thread sees it at the next packet and makes no
more records: 3 to 7 ns a packet. Not measured on a Raspberry Pi.

`Analyzer::datagram` takes UDP datagrams a program received itself
(`Datagram::new`), with the time each came, so the same measurements can be made of live traffic
with no capture file; `Report` serialises with serde.
