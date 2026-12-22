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
[design/analyzer.md](design/analyzer.md). The library behind the command
is the crate `anyway-analyzer`.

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
| `--strict` | off | Exit status 3 when the worst verdict is WARN, 4 when it is FAIL. |

Exit status: 0 when the report was printed (whatever it says, without
`--strict`); 1 when the capture or an SDP file could not be read, with
`error: <file>: <reason>`.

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
under it the clauses.

| Level | Means |
|---|---|
| `pass` | A requirement is met. |
| `info` | A fact no clause bounds: a guess, a class, a figure. |
| `WARN` | A recommendation ("should") is not met, or something is unusual. |
| `FAIL` | A requirement ("shall") is not met, or packets were lost. |
| `n/a` | Not measured; the line says what was missing. |

The figures of a stream:

- **sequence**: lost packets never came; reordered ones came after a
  later packet; a restart is a jump in the numbering as a restarted
  sender makes.
- **packet interval**: the time from each packet to the next, as
  captured. The JSON report has it as a histogram too
  (`interval_histogram`).
- **TS-DF** (time-stamped delay factor, EBU Tech 3337): for each second,
  how far apart the earliest and the latest packet were against their
  RTP timestamps: the buffer that second needed. Its largest value is
  what `sender_timing` holds against AES67's bounds: within 1 packet time
  is "strict", within 17 packet times or 17 ms (the smaller) is "loose",
  and beyond that fails.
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

Two streams with the same SSRC are taken as the two legs of an ST 2022-7
stream: the report gives the skew between them and whether any packet
came on neither.

Of PTP: who leads each domain and what it announces of itself, a guess
at the profile, whether Announce and Sync come at the rate they state,
changes of leader, steps of the leader's time, a port identity used from
two addresses, unanswered Delay_Reqs, and the capture clock's offset
from the leader's time.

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
  same.**
- **The profile is a guess** from the domain number and three intervals;
  several profiles share values.
- **With no description** the sampling rate is the nearest usual rate to
  what the timestamps show, and the channel count is not known (the
  report lists what the payload length would hold as L16, L24 or AM824).

## Not read

IPv6; fragments of IP packets (counted); PTP sent directly over Ethernet
(counted as not IPv4); RTCP; the audio itself; SRTP payloads (the stream
is still timed and counted). Descriptions are read from SAP and from
`--sdp`, not from RTSP or HTTP exchanges in the capture. The list of what
is planned is in the design document.

## Limits

Up to 4096 flows are followed at once and 4096 descriptions kept; more
are counted, not followed. The capture is read a block at a time, so its
size is not bound by memory. Text from the network is printed with
control characters replaced.

## From a program

```rust
use anyway_analyzer::{analyze_capture, Level, Options};

fn worst(capture_file: &[u8]) -> Result<Level, Box<dyn std::error::Error>> {
    let report = analyze_capture(capture_file, &[], Options::default())?;
    Ok(report.worst)
}
```

`Analyzer::datagram` takes UDP datagrams a program received itself, with
the time each came, so the same measurements can be made of live traffic
with no capture file; `Report` serialises with serde.
