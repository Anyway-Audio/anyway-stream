<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Hardware results and measurements

Moved here from the README on 2026-12-19, unchanged but for links. How the checks are run, and the bench's full record: [hardware-testing.md](hardware-testing.md).

## Tried against hardware

Tried against one real device, a Dante AVIO USB-C adapter in AES67
mode, from macOS and from Linux: following its PTP clock, finding its
stream, and receiving it with nothing lost. From Linux on a wired
network the adapter also played a stream Anyway Stream sent (five minutes,
a clean tone with no breaks), and followed Anyway Stream as grandmaster when
given a better priority. On Linux its stream was received for eight
hours on 2026-12-14 with no packet lost or late and the clock locked
throughout (a build of main at ea01724, Fedora 45, the laptop busy with
builds and test runs the whole time; the adapter sent silence, so the
audio itself was not checked). On macOS its stream was received for
eight hours twice: on 2026-12-17, 28,800,448 packets with none lost,
late or reordered and no sender restart; and on 2026-12-20, with the
0.1.0-beta.5 code, 28,799,719 packets with none lost or late, PTP locked
on all 28,800 status lines and the highest PTP jitter 57 µs (silence
again, so again the audio was not checked). On 2026-12-16 three
computers running Anyway Stream (a Linux laptop and two Raspberry Pi 5)
handed the clock between them in a PTP domain of their own on a shared
switch: one served and the other two followed it; when it stopped,
another took over carrying the time on, and the third followed the new
master with one slew of about 10 µs and locked again. The same run with
the three at a mix of PTP 2.0 and 2.1 passed too. Not yet: an hour of the adapter playing
our stream, any other device, a
RAVENNA device, a stream sent from macOS played by the adapter. A stream
sent over Wi-Fi reaches a Dante receiver in pieces. The record is in
[hardware-testing.md](hardware-testing.md).

## Measured

Each figure is one run on one machine, on its date. None is a bound or a
promise.

- 2026-12-15, a 12-thread AMD laptop, Fedora 45, USB 2.5 Gb adapter,
  real-time scheduling granted (`cap_sys_nice`). One-hour send, 3,600,030
  packets: send lateness typical 0.003 ms, worst 0.08 ms, none over
  0.25 ms. One-hour receive, 3,600,013 packets: 0 lost, 0 late, transit
  0.90 to 4.12 ms.
- Same laptop, same day: `send` (2 channels, 1 ms packets) used about 1 %
  of one core and 5.3 MB resident; `receive` under 1 % of one core and
  5.6 MB resident.
- 2026-12-15, macOS 27.2, Apple silicon, USB adapter: one-hour receive,
  3,600,034 packets, 0 lost, 0 late, transit worst 3.38 ms.
- Linux and Mac, one hour each way with every sample compared:
  172,801,968 and 172,802,496 frames, all exact.
- 2026-12-16, the candidate for 0.1.0-beta.1, an x86-64 laptop with a USB
  network adapter, a hardware sender: our cable pulled, the sender's cable
  pulled, the sender power-cycled and a 71 s suspend all recovered with no
  restart of the command and 0 packets lost, playing again 1.3 to 1.6 s
  after the sender's new description.
- Without real-time scheduling: NOT MEASURED.
- PTP jitter while a stream flows: 1 to 3 µs on the Linux laptop, a median
  of 19 µs on the Mac. On the Linux laptop's USB adapter with nothing else
  flowing it reads about 200 µs and stays locked (cause not established).

### How late a sending thread is woken

`crates/anyway-stream/tests/wake_lateness.rs` waits for each packet's
time as a sender does and records how late the system woke it. Nothing
is sent, so this is the least a sender can be late by. Ten minutes a
case; "loaded" is one busy thread a processor at ordinary priority;
"real-time" is the scheduling a host asks for its sending thread. What
the sender does with a late wake, and why:
[how-it-works.md](how-it-works.md#when-the-sending-thread-is-woken-late).

2026-12-22, Windows 11 Pro, an x86-64 desktop with 20 logical
processors. Lateness in µs. "Over the limit" counts wakes later than
AES67-2023 clause 7.5's limit for the packet time. No wake in any case
was later than 100 ms.

The machine was not quiet, so no case here is a clean idle figure: a
virtual machine with 4 processors ran throughout, and other test suites
of ours ran on it during three cases, marked "disturbed" in the table
(by the two logs' times, which are approximate: about 15:52 to 15:53 in
the case of 15:47 to 15:57, about 16:48 to 16:52 in the case of 16:47 to
16:57, and from about 17:08 in the case of 17:07 to 17:17). The case
before the second of them, "125 µs, idle, granted", ended at 16:47:37,
within a minute of that suite's start. The loaded figures stand as
worst cases; the idle ones are to be measured again on a quiet machine.

| Packet | Machine | Real-time | Wakes | p50 | p99 | p99.9 | Worst | Limit, ms | Over the limit | Longest backlog, packets |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 ms | idle | granted | 600,000 | 540.7 | 1021.0 | 1244.7 | 5737.1 | 17 | 0 | 5 |
| 1 ms | idle | not asked | 600,000 | 546.2 | 1029.0 | 1277.2 | 4995.2 | 17 | 0 | 4 |
| 1 ms | loaded | granted | 600,000 | 259.0 | 505.7 | 910.5 | 1026.2 | 17 | 0 | 1 |
| 1 ms | loaded, disturbed | not asked | 600,000 | 565.3 | 1829.8 | 2662.8 | 27896.4 | 17 | 20 | 27 |
| 250 µs | idle | granted | 2,400,000 | 408.8 | 978.1 | 1201.8 | 2334.5 | 4.25 | 0 | 9 |
| 250 µs | idle | not asked | 2,400,000 | 406.4 | 953.7 | 1125.2 | 5969.2 | 4.25 | 7 | 23 |
| 250 µs | loaded | granted | 2,400,000 | 254.8 | 504.5 | 511.3 | 987.7 | 4.25 | 0 | 3 |
| 250 µs | loaded | not asked | 2,400,000 | 484.0 | 1746.3 | 1988.7 | 3372.8 | 4.25 | 0 | 13 |
| 125 µs | idle | granted | 4,800,000 | 406.6 | 964.5 | 1205.5 | 3465.6 | 2.125 | 43 | 27 |
| 125 µs | idle, disturbed | not asked | 4,800,000 | 378.5 | 951.1 | 1195.6 | 6081.0 | 2.125 | 253 | 48 |
| 125 µs | loaded | granted | 4,800,000 | 254.4 | 503.7 | 528.7 | 1001.6 | 2.125 | 0 | 8 |
| 125 µs | loaded, disturbed | not asked | 4,800,000 | 474.8 | 1824.9 | 2138.0 | 6934.3 | 2.125 | 5,104 | 55 |

- With real-time scheduling granted and the machine loaded, the worst
  wake was 1.0 ms at every packet time and none passed the limit.
- Idle with real-time granted, 43 wakes for 125 µs packets still passed
  the limit (worst 3.5 ms). Whether the machine's other work caused
  them is not known.
- Idle, the wakes were later than loaded with real-time granted (p50
  about 0.4 to 0.5 ms against 0.25 ms), in the undisturbed idle cases
  too. Cause not established.
- Linux and macOS: NOT MEASURED at this length. A 5 s look on a heavily
  loaded 12-thread Linux laptop, real-time refused, 125 µs packets: p50
  about 45 µs, p99 2.3 to 2.7 ms, worst 5 to 7 ms, about 1.5 % of wakes
  over the limit.
