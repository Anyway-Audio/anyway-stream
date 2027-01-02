<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Platforms

Moved here from the README on 2026-12-19, unchanged but for links. What runs where, on what it has been tried, and Windows.

| | The library (`anyway-stream`, `anyway-stream-audio`, `anyway-stream-proto`, `anyway-dns`) | The command (`anyway`) | The sound card |
|---|---|---|---|
| Linux | In beta 1. Run on real hardware on one machine, an x86-64 laptop with a USB network adapter, kernel 7.3, PipeWire 1.6: on Fedora 44 for the checks of 2026-12-12, on Fedora 45 from 2026-12-13 (the 8-hour receive included). CI: the container image `fedora:45` (pinned by digest), on x86-64. A Raspberry Pi 5 (Debian 13, aarch64, kernel 6.18) has received a hardware sender's stream for ten minutes and a Anyway Stream stream for five with nothing lost (receive only so far). | In beta 1, as the library. | The PipeWire card (`send --card`, `receive --card`, build feature `pipewire`): on its own track, first version, tried on that one machine. |
| macOS | In beta 1. Run on real hardware on one Mac, on macOS 27.2.1 and 27.3, Apple silicon. Intel Macs never run. CI: GitHub's macOS runner. | In beta 1, as the library. | The Core Audio card (`anyway card`, plug-in in `macos-driver/`): on its own track, single-user Macs only for now. |
| Windows | Planned, not yet supported (#25). The workspace's tests, the loopback PTP and multicast DNS tests included, pass on one real machine (Windows 11 Pro, x86-64, MSVC toolchain, 2026-12-16), on loopback only; CI runs the same. Sent, received and followed PTP on a real network, 10 minutes at a time (2027-01-01), see [Windows](#windows). | Planned, not yet supported. Sent and received a stream exact for 10 minutes on a real network (2027-01-01). | Planned. Stage 1 of the kernel driver (`windows-driver/`) builds with the EWDK and passed its first gate in a test-signed virtual machine (2026-12-17: loaded, 10 min render and capture, 20 install cycles, Driver Verifier on); not signed for release, no link to the engine yet. |

Other Linux distributions: the code builds there in principle, but none has
been tried. Windows is planned and not yet supported. Intel Macs have never
been tried (see [HELP-WANTED.md](HELP-WANTED.md)).

Tested with Audinate's stack only: every hardware check so far is against
one Dante device in AES67 mode. No RAVENNA device and no other maker's
gear has been tried; the maintainer has waived those for the first beta
(they are wanted for 1.0). The minimum versions are not known: nothing
older than the versions above has been tried. What has been checked, on
what, is in [hardware-testing.md](hardware-testing.md).

**The sound cards are on their own track.** The macOS Core Audio card and
the Linux PipeWire card are not part of the first beta of the library and
the command: they stay alpha, and change on their own schedule. How to
build and use them is unchanged: [macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md)
and [linux-sound-card.md](linux-sound-card.md).

**Versions.** The path was alpha.N, now `0.1.0-beta.18`, then release
candidates, then 1.0. 1.0 needs ST 2110-30, ST 2022-7 and Windows support.
ST 2110-30 is built: levels A to CX for sending and receiving, with the
ST 2059-2 follower profile, against hardware at Level A only (48 kHz,
1 ms, 2 channels) and on loopback for the rest; what is met and what is not is in
[st2110-30.md](st2110-30.md). ST 2022-7 is built for sending
and receiving (the library and `anyway receive`), tested on loopback only (see
[st2022-7.md](st2022-7.md)). What is frozen at beta 1:
[stability.md](stability.md). Severity of defects: [SEVERITY.md](SEVERITY.md). Every command and flag: [COMMAND.md](COMMAND.md).

## Windows

Windows support is planned, not yet supported, and in flight: tracked in
[#25](https://github.com/Anyway-Audio/anyway-stream/issues/25).

What exists today:

- CI builds and lints the library (`anyway-stream`, `anyway-stream-proto`,
  `anyway-dns`, `anyway-stream-audio`), the `anyway` command (without the
  PipeWire card, which is Linux's) and `anyway-bench` for Windows, on
  GitHub's Windows runner, and runs the workspace's tests there, with the
  loopback tests behind the `test-hooks` feature (PTP served and
  followed between two processes, multicast DNS drivers, the bench
  tool's two roles). That job is not yet a required check.
- On one real machine (Windows 11 Pro, x86-64, Rust 1.95 with the MSVC
  toolchain, 2026-12-16 and -17), on loopback only: one run of `cargo
  test --workspace` on this tree gave 1,367 passed, 0 failed, 18
  ignored (two tests left out: one 14-minute memory test, and the one
  browse test that would bind port 5353 on every interface), and the
  `test-hooks` loopback tests passed (run on the tree just before the
  last merge, which changed only two test files outside them). At that time the machine accepted
  loopback sends to groups nobody had joined (see below). `anyway send --free-run` and
  `anyway receive --sdp ... --stream-clock` on 127.0.0.1 carried a
  stream for 6 s: 6,003 packets, none lost (a debug build).
- Windows pieces of the library: real-time scheduling for the threads
  that keep time (MMCSS, the "Pro Audio" task), a local clock that stops
  while the machine sleeps (unbiased interrupt time, as on Linux and
  macOS; Rust's `Instant` counts sleep on Windows), noticing a sleep
  (interrupt time against it), discarding the PTP messages queued before
  one, telling that the interface went away and came back (from the
  system's list of adapter addresses, and the errors a send gets), and
  waits between packets on a high-resolution timer, one per thread
  (`std::thread::sleep` makes and closes such a timer at each call). All
  have run under their tests on that one machine; no Windows machine
  has slept or lost an adapter under them.
- Multicast DNS reads each packet's interface and destination
  (`WSARecvMsg` with `IP_PKTINFO`), so the browsers take only packets
  sent to the group, as on Linux and macOS. A read error that is one
  datagram's (one longer than the buffer, `WSAEMSGSIZE`; an ICMP report
  of an earlier send, `WSAECONNRESET`, which is also turned off with
  `SIO_UDP_CONNRESET`) no longer pauses a receive thread. On loopback,
  `anyway-stream`'s PTP, RTP and SAP receivers are bound to 127.0.0.1, not
  0.0.0.0 (the multicast DNS socket still is). Multicast DNS on more than
  one interface at once has not been run on Windows.

What does not exist yet:

- Stamps by the system or the network card: arrival times are read by the
  program.
- No sound card. An ASIO driver (for programs that use ASIO), then a
  kernel driver (a card every program sees), are planned and not started.

On a real network (2027-01-01, Windows 11 Pro, x86-64, a Realtek 1 Gb/s
port, a Linux laptop on the same switched network; 48 kHz, L24, 2 channels,
1 ms packets, each sender on its own clock):

- **Sending, the code after 0.1.0-beta.18:** twice 10 minutes, 600,000
  packets each, none lost, repeated or out of order, and every one of the
  57,600,000 samples as it was made. At the receiver half the packets came
  within 0.41 ms of the earliest, 99.9 % within 1.34 ms, the latest 2.3 ms
  after it. The sender's own figure: 0.35 ms late typically, 2.1 ms at worst.
  Its processor time: 3 to 4 % of one processor. A group that no machine had
  joined was sent to without an error.
- **Sending by the network's PTP clock, the same code:** 10 minutes, 599,999
  packets, none lost, repeated or out of order, every sample as it was made;
  99.9 % within 1.41 ms of the earliest, one packet later than 4 ms (4.2 ms).
- **Receiving, the same code:** twice 10 minutes, once beside `anyway ptp` and
  once while it sent by PTP: 600,001 and 599,978 packets, none lost or late,
  and both recordings right in every one of their 28.8 million frames. Packets
  were read up to 31 ms late. Its processor time: 2 to 3 % of one processor.
- **Following PTP, the same code:** locked through 11 minutes to a leader with
  a GNSS receiver; its own figures: jitter 129 µs in the median, 297 µs at
  most, delay 254 µs in the median, 533 µs at most (stamps by the program).
  With 0.1.0-beta.4, 31 minutes: 108, 262 and up to 464 µs. How far its clock
  was from the leader's was not measured from outside.
- Receiving and PTP need an inbound rule in the Windows firewall. Without one
  the program hears neither, and `anyway doctor` names the firewall and the
  command that opens it; with the rule it found the leader at once.
- Not run there: longer than these minutes, a sound device, two networks at
  once, other makes of network card.
