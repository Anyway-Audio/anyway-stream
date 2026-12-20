<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Trust and the network

Moved here from the README on 2026-12-19, unchanged but for links. The readers, their limits and what a hostile host can still do: [robustness.md](robustness.md).

Anyway Stream is for a trusted LAN only, as AES67 is. AES67 has no
authentication and no encryption, and none of the protocols used here
says who sent a packet. Anyone on the network can:

- announce streams over SAP;
- forge PTP: claim another endpoint's identity (a clash of identity),
  send a stray Announce, or send an Announce without any Sync;
- forge multicast DNS answers;
- send audio to a stream's address.

What Anyway Stream bounds:

- No packet makes it panic.
- A sample rate above 384 kHz is refused, and a stream's receive ring is
  capped at 64 MiB; every table the network fills is bounded.
- Names from the network are escaped before they are printed.
- A master that announces but sends no Sync is dropped and barred.
- PTP is heard only from the interface it runs on (Linux and macOS; not
  checked on Windows), and with `--ptp-on-link-only` only from that
  interface's subnets or link-local addresses; at most 512 Syncs and 512
  exact copies a second from the master are measured, from a steadily
  refilled bucket; a path delay is bounded, and
  a large change of it is said and relocked on; a grandmaster change is
  taken at most once in 10 s; Delay_Reqs are answered at a bounded rate.
  PTP is unauthenticated: a host on the network that sends Syncs under
  the grandmaster's identity can pull the time given. Anyway Stream does not
  prevent this; it says when the master looks contested.
- PTP serving is refused on Wi-Fi and on a link not known to be wired.
  Otherwise it serves whenever its clock is the best on the network, at
  priority1 250 with its true quality: behind any clock announcing 249
  or less, ahead of any announcing 251 or more (simulated). Known gap:
  on macOS an Android phone tethering over USB probably reads as wired
  (not verified), as a tether on `cdc_ether` does on Linux.
- What was dropped or left out is counted.
- `send --serve-sdp` listens on one TCP port of one interface, for
  loopback, that interface's subnet and `--sdp-allow` only, with bounded
  connections, request size and time; it serves descriptions only, with
  no TLS and no authentication (see [COMMAND.md](COMMAND.md), "Serving a
  stream's description").

ST 2022-7 receive (`ReceiveSession::start_redundant`, and `anyway receive` of a
duplicated stream)
needs both networks trusted: either leg can take over the stream. One
lying leg can carry the stream ahead until the honest leg's packets are
stale, and then take it anywhere for the rest of the session, or
substitute audio with copies that come first; a second leg on a less
trusted network does not leave the trusted leg in charge. The check that
a leg takes only what was sent to its own address or group exists on
Linux and macOS only; on Windows it is off: a multicast leg is bound to
`0.0.0.0` and takes a unicast datagram to its port from any interface, so
a host on one network can feed what is counted as the other leg (a unicast
leg is bound to its own address and is not open to this).

What it does not stop: a forged Announce of a better master will be
followed, and forged audio sent to a stream's address will be played. Do
not run it on an untrusted or public network. The readers, the limits and
what a hostile host can still do are in
[robustness.md](robustness.md). Security reports: see
[SECURITY.md](../SECURITY.md).
