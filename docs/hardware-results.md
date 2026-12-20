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
