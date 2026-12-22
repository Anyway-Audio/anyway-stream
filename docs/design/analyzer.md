<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The stream analyzer: design

Status: phase 1 is built (the library `anyway-analyzer` and `anyway
analyze <capture>`). The desktop application's screens (Anyway Route) are
phase 3 and are not in this repository. The user's guide is
[../analyzer.md](../analyzer.md).

## What it is for

Someone with a capture of an audio network, or a machine on it, wants to
know: is this stream what its description says, is its sender's timing
within what AES67 asks, are its timestamps taken from PTP, is anything
lost, and is PTP itself in order. The analyzer answers with figures, and
with verdicts that each name the clause they are held against, so that a
"FAIL" can be argued with the standard open.

EBU LIST is the reference tool of this kind and was looked at for which
questions are worth asking. None of its code was read or copied; the
methods here are taken from the standards named beside each measure.

Standards cited (clause numbers only; the texts are copyrighted): AES67-2023,
SMPTE ST 2110-10:2022, ST 2110-21:2022, ST 2110-30:2025, ST 2110-31:2022,
ST 2022-7:2019, ST 2059-2:2021, RP 2110-25:2023, ER 1009:2023, IEEE
1588-2019, EBU Tech 3337, and RFC 3550, 3551, 4566, 4570 and 7273.

## One base

All of it is one crate, `crates/anyway-analyzer`, with no I/O: no
sockets, no files, no clock but the times given with the packets. It
builds for `wasm32-unknown-unknown` (checked), with and without its one
optional dependency.

- It reuses this repository's parsers and adds none of its own for a
  protocol: `anyway_stream_proto::rtp` (RTP), `sdp` and `fmtp` (session
  descriptions), `sap` (announcements), `ptp` (PTP messages, clock
  quality texts) and `ts_df` (the TS-DF sum of EBU Tech 3337). New here
  are only the frame decoder (Ethernet, VLAN tags, Linux cooked captures,
  raw IP; IPv4; UDP) and the measurements.
- Input is one packet at a time, in the order seen:
  `Analyzer::frame(link, time_ns, bytes)` for a captured frame, or
  `Analyzer::datagram(&Datagram)` for a UDP datagram a program received
  itself (DSCP and TTL are optional there: a socket gives them only when
  asked). `Analyzer::describe(sdp)` adds a session description; SAP
  announcements among the packets are read too.
- `Analyzer::report()` may be called at any point and gives a `Report`:
  plain structs, enums as lower-case strings, all `serde::Serialize` and
  `Deserialize`, and `Display` for the text report. `Report::schema` is
  1.
- Capture files are behind the `pcap` feature (on by default):
  `read_capture(&mut analyzer, reader)` reads pcap and pcapng from any
  `std::io::Read` a block at a time, and `analyze_capture(bytes, ..)`
  from bytes in memory. The reader is the crate `pcap-file` 3 (pure
  Rust, MIT; `cargo deny check` passes with it; it brings `byteorder`,
  `derive-into-owned`, `once_cell` and `thiserror`).

How each caller uses it:

| Caller | Feeds | Gets |
|---|---|---|
| `anyway analyze` (this repository) | a capture file through `read_capture` | the text or JSON report |
| Anyway Route's core (later) | `Analyzer::datagram` from the sockets it already has, or a capture file | `Report`, on its own cadence |
| The page (later, WASM) | a capture file the user drops, as bytes (`analyze_capture`), or reports from the core as JSON | `Report`, deserialised by the same types |

No measurement lives in the command: `tools/anyway-cli/src/analyze.rs`
opens the files, calls the library and prints.

## Time

Every packet comes with the time it was seen, in nanoseconds on "the
capture's clock" (for a capture file: its timestamps, since 1970). Three
things are measured against time, and they need different things of
that clock:

| Measure | Needs of the capture's clock |
|---|---|
| Intervals, TS-DF, RFC 3550 jitter, the measured sampling rate | only that it runs steadily over a second or so |
| Skew between ST 2022-7 legs | that both legs were stamped by the same clock |
| RTP timestamps against PTP | its offset from PTP time |

The offset from PTP time is taken, in this order:

1. From PTP in the capture. The capture point stands where a follower
   would. A Sync seen at capture time `t2` that carries origin time `t1`
   (its own, or its Follow_Up's, corrections taken off) gives `t2 − t1`:
   the capture clock's offset plus the delay from the leader. A Delay_Req
   seen at `t3` whose Delay_Resp carries `t4` gives `t4 − t3`: the delay
   to the leader less the offset. These are the two differences of IEEE
   1588-2019 clause 11.3 with the capture point in the follower's place.
   Over the capture the smallest of each is kept (the least delayed
   packets); half their difference is the offset, half their sum the path
   delay, the two directions taken as equal. With no Delay_Req and
   Delay_Resp pair the offset is the smallest `t2 − t1` alone, which
   holds the one-way delay; the report says which (`offset_method`).
   The domain used is the one a stream's `ts-refclk` names, else
   `Options::ptp_domain`, else the domain with the most Syncs.
2. From what the caller says of the capture's clock
   (`Options::capture_clock`): UTC (PTP time is ahead by
   `utc_offset_s`, 37) or PTP time itself.
3. Otherwise it is not measured, and the verdict says so.

Limits of 1: one offset for the whole capture, so a capture clock that
drifts against PTP smears the figure by its drift; and a capture point
that is not on the path between the requester and the leader gives a
path delay that is not a follower's.

## What is measured of an audio stream

A stream is the packets of one RTP synchronisation source from one IP
source to one destination address and port. A flow is reported as a
stream when a description names its destination, or when it shows 8
packets nearly all (3 in 4) each the next in sequence; payload types 72
to 76 (RTCP) are left out. Up to 4096 flows are followed.

| Measure | How | Defined by |
|---|---|---|
| Packets, payload types, payload lengths, markers | counted | RFC 3550 5.1 |
| Frames in a packet | the most seen RTP timestamp step between packets in order | AES67-2023 7.2 |
| Sampling rate | the description's; with none, the timestamps' advance against the capture's clock taken as the nearest usual rate within 2 % (after 16 packets and 200 ms); else unknown | AES67-2023 7.1 |
| Packet time | frames in a packet over the rate | AES67-2023 7.2, ST 2110-30 clause 7 |
| Loss, reordering, duplicates, restarts | sequence numbers in a 4096-packet window; a jump of 3000 or more is a restart | RFC 3550 A.1 |
| Packet interval (min, mean, max, deviation) and its histogram | arrival to next arrival; 30 fixed buckets, fine around 125 µs and 1 ms, with edges at 17 ms and 20 ms | RP 2110-25 4.11.2 |
| TS-DF, each whole second and the largest | `anyway_stream_proto::ts_df` | EBU Tech 3337 3.1, RP 2110-25 4.11.1 |
| Interarrival jitter | the running estimate, in nanoseconds | RFC 3550 6.4.1 |
| Arrival less RTP timestamp ("audio latency" at the capture point) | arrival moved to the time reference, less the time the timestamp names with the description's media clock offset; exact in integers, continuous across the timestamp's wrap. Its largest value is the least link offset a receiver at the capture point could keep: link offset itself is a receiver's property and is not on the wire | RP 2110-25 4.11.3, ST 2110-10 7.3, 7.5 and 7.8, AES67-2023 7.4 |
| DSCP, TTL, VLAN, largest datagram | as seen at the capture point | AES67-2023 6.2 and 6.3, ST 2110-10 6.3 |
| ST 2022-7 pair: packets on both legs, on one, on neither; skew | two streams with the same SSRC are a pair; a packet's twin is the same sequence number and timestamp among the other leg's newest 4096 | ST 2022-7 clauses 6 and 7 |

### Stream verdicts

Levels: `pass` (a requirement met), `info` (a fact no clause bounds),
`warn` (a "should" not met, or unusual), `fail` (a "shall" not met),
`not_measured` (with what was missing).

| Check | Pass | Warn | Fail | Clause |
|---|---|---|---|---|
| `sequence` | nothing lost, late or twice | reordered, duplicate or restarted | any packet lost | RFC 3550 A.1 (the counting; no standard allows a loss rate, so one lost packet fails) |
| `packet_time` | (info) names the packet time and whether AES67 requires or recommends it | packets in order advance the timestamp unevenly | | AES67-2023 7.2 (7.2.1, 7.2.2) |
| `sender_timing` | largest TS-DF within 1 packet time ("strict") | within the smaller of 17 packet times and 17 ms ("loose") | beyond it | AES67-2023 7.5; method EBU Tech 3337 3.1, RP 2110-25 4.11.1; ST 2110-31 5.6 for AM824 |
| `rtp_timestamp` | mean arrival less timestamp from −1 ms to 1 s (info when nothing describes the stream) | outside that | | ST 2110-10 7.3, 7.5, 7.8; RP 2110-25 4.11.3. The two bounds are this tool's own |
| `dscp` | 34 (AF41) on every packet | anything else | | AES67-2023 6.2, Table 1 |
| `ttl` | (info) the value | more than one value | | none |
| `datagram_size` | within both limits | RTP payload over 1440 bytes | UDP size over 1460 octets, or over the description's `MAXUDP` | ST 2110-10 6.3, 8.6; AES67-2023 6.3 |
| `payload_type_constant` | | more than one payload type | | RFC 3550 5.1 |
| `sdp_payload_type` | the same | | differs | AES67-2023 8.4, RFC 4566 6 |
| `sdp_packet_time` | frames in a packet as `ptime` gives | | differs | AES67-2023 8.1 |
| `sdp_sample_rate` | measured rate within 2 % | | beyond | AES67-2023 7.1, ST 2110-10 7.4 |
| `sdp_channels` | payload length is frames × channels × sample size | | differs, or not a whole number of samples | AES67-2023 7.1, RFC 3551 4.1 |
| `sdp_ts_refclk` | names the grandmaster the capture's domain announces; or says traceable and the leader is (PTP timescale, time traceable, accuracy within 250 ns) | names another grandmaster; traceable not borne out | no `ts-refclk` | AES67-2023 8.2, ST 2110-10 8.2, RFC 7273 4 |
| `sdp_mediaclk` | `direct=0` | (info) another offset, or not direct | no `mediaclk` | AES67-2023 8.3, ST 2110-10 8.3 and 7.3 |
| `sdp_source` | packets come from the source filter's address | from another | | ST 2110-10 8.4, RFC 4570 3 |
| `sdp_ttl` | wire TTL at or under the described | over it | | RFC 4566 5.7 |
| `st2110_level` | (info) the sender level its rate, packet time and channels are within | | | ST 2110-30 clause 7 (Table 2); ST 2110-31 clause 7 |
| `st2022_7_skew` | (info) the narrowest receiver class that takes the path differential seen | | beyond class C (450 ms) | ST 2022-7 clause 7, Table 1 (low bit rate) |
| `st2022_7_recovery` | no sequence number missing on both legs | | any missing on both | ST 2022-7 clauses 6, 7 |

### Sender timing, and why not ST 2110-21

ST 2110-21 gives senders a timing model with classes (narrow, wide) and
is the model for a "sender timing verdict". Its scope (clause 1) is video
senders; it defines no model and no class for audio. What the standards
do define for audio:

- AES67-2023 clause 7.5: a sender should transmit within 1 packet time
  of the nominal time and shall within 17 packet times or 17 ms,
  whichever is smaller (and receivers buffer 3, or 20, packet times).
  ST 2110-30 takes AES67's requirements; ST 2110-31 clause 5.6 points at
  the same clause.
- RP 2110-25 clause 4.11.1: the measurement of that variation is TS-DF
  as EBU Tech 3337 defines it, in periods of 1 second.

So the verdict has two classes in ST 2110-21's manner, "strict" and
"loose", from AES67's two bounds, measured as the largest TS-DF. It is
measured where the capture was taken: the network's jitter up to that
point is in it, so a fail far from the sender is the sender's and the
network's together.

## What is measured of PTP

Each domain seen on UDP ports 319 and 320 (IPv4) is reported: message
counts by type; every port that announced itself or sent Sync, with the
addresses it sent from, its last Announce (grandmaster, priorities,
class, accuracy, variance, steps removed, time source, UTC offset, and
the timescale and traceable flags), its stated and measured Announce and
Sync intervals, one-step or two-step; the leader (the port sending
Sync; another port becomes the leader with its second Sync in a row);
changes of leader or of the grandmaster it announces; steps of the
leader's time against the capture clock (over 1 ms between two Syncs);
the capture clock's offset and the path delay (see "Time"); peer delay
where Pdelay messages are seen; unanswered Delay_Reqs; and the DSCP of
event and general messages.

The profile is a guess from the domain number and the leader's three
intervals: every profile whose ranges hold them "fits", and the one
whose defaults most of them are is named. The tables are AES67-2023
A.2.2, ST 2059-2:2021 6.5.2 and 6.5.3, and IEEE 1588-2019 I.3.2.

### PTP verdicts

The last column names the Anyway Route alert (pull request 122 there)
whose rule the check applies to a capture.

| Check | Pass | Warn | Fail | Clause | Route alert |
|---|---|---|---|---|---|
| `ptp_profile` | (info) the guess | | | AES67-2023 A.2.2, ST 2059-2 6.5.2, 1588-2019 I.3.2 | |
| `ptp_leader` | (info) the leader's Announce in words | Sync from a port that sent no Announce | | 1588-2019 7.6.2, 13.5, 9.5.8 | |
| `ptp_announce_interval` | measured mean within 30 % of the stated interval | outside | | 1588-2019 9.5.8 | |
| `ptp_sync_interval` | the same for Sync | outside | | 1588-2019 9.5.9.2 | |
| `ptp_excess_traffic` | Sync rate over each 10 s at most 1.5 times the stated | over | | ER 1009 5.9 | `ptp_excess_traffic` |
| `ptp_delay_responses` | every Delay_Req answered | some not | | ER 1009 5.6, 1588-2019 11.3 | (the `delay_resps_missing` counter) |
| `ptp_leader_changes` | none | one or more | 3 within 10 minutes | ER 1009 5.11, 1588-2019 9.3 | `leader_changed`, `leader_thrashing` |
| `ptp_master_contested` | each port identity from one address, one port sending Sync | Syncs from a second port while the leader goes on | one port identity from two addresses | ER 1009 5.2 | `master_contested` |
| `ptp_time_steps` | none | one or more | | ER 1009 5.12, 5.13 | `leader_stepped` |
| `ptp_path_delay` | (info) the figure | | | 1588-2019 11.3, 11.4 | |
| `ptp_dscp` | event messages all 46 (EF) | otherwise | | AES67-2023 6.2, Table 1 | |

Route's alerts that need a running follower (clock unlocked, sync lost,
resyncing, step held, clock role changed) have no meaning for a capture
and are not here. Route's path-delay-jump alert needs the path delay as
a series; phase 1 has one figure for the capture (see "Not yet").

## Bounds

A capture is input from the network: nothing in it may make the analyzer
use memory without bound or panic. 4096 flows (further ones are counted,
not followed); 4096 descriptions; 1024 ports and 1024 requesters a PTP
domain; 256 of each kind of event kept one by one (the counts cover all);
3600 TS-DF periods kept one by one; up to 8192 packets of a stream held
while its rate is not known; 16 different values of each tallied field.
A stream costs a few KiB, about 70 KiB once it is a leg of a pair. Text
from the network (a session's name) is printed with control characters
replaced and cut at 80 characters. The parsers are the fuzzed ones of
`anyway-stream-proto`; the frame decoder is tested against every
truncation of a frame.

## Not yet

Phase 2 (library and command):

- Path delay and offset as series over the capture, and with them
  Route's path-delay-jump rule and a capture clock's drift.
- IPv6, IP fragments put back together, PTP over Ethernet (ethertype
  0x88F7), unicast PTP negotiation, the ST 2059-2 synchronisation
  metadata TLV, management messages (profile identity from
  CLOCK_DESCRIPTION, which would turn the profile guess into a reading).
- RTCP sender reports (timestamp pairs), SRTP streams (counted as RTP
  today, their payload not looked at), AM824 payload checks (ST 2110-31
  5.4: preambles, block starts), audio content (silence, level).
- Descriptions over RTSP or HTTP seen in the capture; ST 2110-10 `DUP`
  groups from the description as the pairing (today: the same SSRC).
- The sender's stated delay (`TSDELAY`, ST 2110-10 8.7) and timestamp
  mode (`TSMODE`) held against the measured arrival less timestamp.
- A measured receiver model: the buffer a receiver of 3 and of 20 packet
  times would have under-run with (AES67-2023 7.5).
- Live capture in the command (`anyway analyze --live`), which needs a
  raw socket and so a permission; the library needs nothing new for it.

Phase 3 (Anyway Route, after its page pull requests land): the core
feeds `Analyzer::datagram` from the traffic it receives, or opens a
capture file; the page shows the report (verdict list with clauses,
interval histogram, TS-DF series, PTP timeline) from the same types
through WASM.

## Tests

- Unit tests beside each part (frame decoder, sequence counting, timing,
  profile guess, statistics).
- `crates/anyway-analyzer/tests/synthetic.rs`: captures built in the
  test, each fault put in on purpose and required to come out as its
  figure and its verdict: a clean stream and leader (every check
  passes, the offset and path delay recovered exactly), a description
  wrong in every field, loss, reordering and duplicates, bursts and late
  packets against the timing bounds at 1 ms and 125 µs, the histogram,
  no description, the capture clock as UTC, timestamps not from PTP,
  DSCP and datagram size, an ST 2022-7 pair with skew and loss on each
  and on both legs, a change of leader and thrashing, a contested port
  identity, a step, excess Syncs and unanswered Delay_Reqs, the ST
  2059-2 guess; and pcap (nanosecond and microsecond), pcapng, JSON
  round trip, files that are not captures or break off.
- `crates/anyway-analyzer/tests/loopback_capture.rs`: tcpdump captures
  an RTP stream and PTP messages (domain 110) sent over the loopback
  interface, in a network namespace locally and in the container in CI;
  the analyzer reads tcpdump's file.
- `tools/anyway-cli/tests/analyze.rs`: the command's text, JSON, `--sdp`,
  `--strict` and its refusals.

Not tested: a capture from a real AES67 device or grandmaster, and one
taken with hardware timestamps. The bench plan is in the pull request.
