<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Trust and the network

Moved here from the README on 2026-12-19, unchanged but for links. The readers, their limits and what a hostile host can still do: [robustness.md](robustness.md). What the network itself should do (PTP-aware switches, leader-only ports, IGMP, QoS, ports, Wi-Fi, edges): [network-guide.md](network-guide.md).

Anyway Stream is for a trusted LAN only, as AES67 is. AES67 has no
authentication and no encryption, and none of the protocols used here
says who sent a packet. Anyone on the network can:

- announce streams over SAP;
- forge PTP: claim another endpoint's identity (a clash of identity),
  send a stray Announce, or send an Announce without any Sync;
- forge multicast DNS answers;
- send audio to a stream's address.

A link between sites (`anyway link`) runs only over private and VPN
addresses, and is not encrypted: what a stranger there can and cannot do is
in [design/wan-links.md](design/wan-links.md#without-keys-what-a-stranger-cant-do).

What Anyway Stream bounds:

- No packet makes it panic.
- A sample rate above 384 kHz is refused, and a stream's receive ring is
  capped at 64 MiB; every table the network fills is bounded.
- Names from the network are escaped before they are printed.
- A leader that announces but sends no Sync is dropped and barred.
- PTP is heard only from the interface it runs on (Linux and macOS; not
  checked on Windows), and with `--ptp-on-link-only` only from that
  interface's subnets or link-local addresses; at most 512 Syncs and 512
  exact copies a second from the leader are measured, from a steadily
  refilled bucket; a path delay is bounded, and
  a large change of it is said and relocked on; a grandmaster change is
  taken at most once in 10 s; Delay_Reqs are answered at a bounded rate.
  PTP is unauthenticated: a host on the network that sends Syncs under
  the grandmaster's identity can pull the time given. Anyway Stream does not
  prevent this; it says when the leader looks contested.
- A clock that serves by address (`--ptp-unicast-serve`, off by default)
  sends beyond its own link only to addresses you listed. PTP has no proof
  of address, so somebody can ask in another machine's name:
  - *On the link, in a neighbour's name.* One message of 102 octets brings
    that neighbour 10 s of messages (some 13 kB, or 24 kB at the fastest rate
    given); a second one 3 to 10 s later up to 60 s more (up to 88 or 168 kB in all). By
    asking again it goes on, for every place not kept for a listed machine: 64
    in all, together up to 160 kB a second. New neighbours are refused
    meanwhile; machines that are served keep their time. None of it leaves the
    link.
  - *From beyond the link, in a neighbour's name,* without seeing the answer:
    ten Announces for a message, however often; to a machine that is being
    served, up to 60. At most 16 neighbours are on their first grant at a time,
    so 16 such names, asked for again every 10 s, take every place for new
    ones. A machine that asks this clock by its name takes the place of one that
    never did: a new Anyway does so with its second message and gets in, but
    linuxptp's `ptp4l` (4.4) does not until it has been granted something, and is
    refused meanwhile. Those that are served, and those listed, lose nothing.
  - *In the name of an address you listed,* where the network lets forged
    sources through: one message brings it up to 300 s of messages, some
    375 kB, or 720 kB at the fastest rate, across the routers. And eight a
    second hold back that machine's own requests. List only what you need.
  - In their own names, strangers beyond the link get no answer and take
    nothing from anybody.
- A clock that gives its time to other networks (`--lead-on`, off by
  default; what is said here holds for each of them, and what somebody does
  in one changes nothing in the others) hears nothing there that could change the time here. Anybody
  *there* can stop it, as PTP proves no name. Quiet for as long as it goes on:
  a forged better clock with Syncs, or another time in the name of the clock
  here. Off, and back by itself some seconds after the last: a copy of the
  Announces and Syncs of the clock here ("both ports are in one network"), and
  Announces of another PTP domain alone while it looks at the network (at the
  start, after its cable or a sleep). Stopped until a person answers: two
  forged Announces in its own name. The outcome is silence or a question there,
  never a wrong time from this computer. Better Announces without Syncs are said
  and not obeyed. A burst of made-up names does not make it forget the devices
  by which it knows the network, nor does a crowd of worse clocks hide a better
  one; whoever goes on for over a minute with more names than it keeps (32) can
  take the places of devices that have been silent for as long, and with as many
  *better* clocks (16) can hide one. With `--lead-ask`, a forged clock there
  that leads while this port is silent can make a jump look small, so that it is
  not asked about. Senders beyond a router are heard, as here, unless
  `--ptp-on-link-only` is given. Its Delay_Resps are limited as a serving
  clock's are, on a count of its own. The computer itself then stands in both
  networks: what else on it listens on every interface can be reached from both.
- A clock that may serve takes the role from the leader it follows,
  when that leader announces worse, only at its second worse Announce in
  a row: one stray or forged worse Announce changes nothing (SMPTE ER 1009
  5.11).
- Counters a host can watch for the attacks SMPTE ER 1009 5.4 to 5.7
  describe (`ClockStatus`): Delay_Reqs sent and those left unanswered
  for 1 s (`delay_reqs_sent`, `delay_resps_missing`), Syncs and
  Announces from the leader followed (`leader_syncs`, `leader_announces`)
  beside the intervals it states (`leader_sync_log_interval`,
  `leader_announce_log_interval`). A Sync rate well over the stated one
  is a sign of forged Syncs; nothing here acts on it.

Two opt-in controls, off by default because each can stop a real
grandmaster being followed (the owner's decision, 2026-12-20; the best
clock leads by default):

- **An allow-list of grandmasters** (`PtpConfig::allowed_grandmasters`,
  `PtpService::set_allowed_grandmasters`, `anyway ptp sys
  --ptp-allowed-grandmaster`; against a rogue leader, SMPTE
  ER 1009 5.2 and 5.11). An Announce naming any other grandmaster is
  refused: that clock never qualifies, is not followed, and does not keep
  this clock from serving. This clock's own identity always counts as
  listed. A leader followed that names an unlisted grandmaster twice in a
  row, or that a new list leaves out, is left. Refusals are said
  (`PtpEvent::GrandmasterRefused`, at most once a minute per identity and
  8 a minute in all) and listed (`ClockStatus::refused_grandmasters`, up
  to 8 heard in the last minute), so the tables stay bounded. What it
  does not do: an Announce is not authenticated, so a host that forges
  Announces naming a listed grandmaster (or sends Syncs under its
  leader's identity) is not stopped by the list. A better clock added
  later is not followed until it is listed.
- **A step guard** (`PtpConfig::max_step_ns`, `PtpService::set_max_step`,
  `anyway --ptp-max-step <MS>`; against delay and replay, SMPTE ER 1009
  5.12). While the grandmaster's identity stays the same, a change in its
  time beyond the limit is held, not followed: the time given before runs
  on at the leader's rate (holdover), `PtpEvent::StepHeld` is said once,
  and `ClockStatus::step_held` stands until the host accepts the step
  (`PtpService::accept_step`), the leader's time comes back within the
  limit, the guard is turned off, or the grandmaster changes (a new
  grandmaster is followed as ever). What it does not do: a forger who
  moves the time by less than the limit, or slowly, is followed, and a
  forger who names a new grandmaster is followed too (the allow-list is
  the control for that).
- PTP serving is refused on Wi-Fi and on a link not known to be wired.
  Otherwise it serves whenever its clock is the best on the network, at
  priority1 250 with its true quality: behind any clock announcing 249
  or less, ahead of any announcing 251 or more (simulated). Known gap:
  on macOS an Android phone tethering over USB probably reads as wired
  (not verified), as a tether on `cdc_ether` does on Linux.
- What was dropped or left out is counted.
- `anyway ptp audio on` (Linux; see [ptp-audio.md](ptp-audio.md)) opens two things
  to every program on the same computer, and nothing to the network: reading the
  card's clock, and a local socket that says whom it follows. Neither can change
  anything. Reading a card's clock can disturb others that use it a little. What other
  users of the computer name, own or ask cannot stop the service or keep others from an
  answer: see [ptp-audio.md](ptp-audio.md), "What is in the way" and "The socket". The
  service follows any leader the network elects, so a forged one can move the
  card's clock; a single forged time message cannot. It has no right to set the
  computer's.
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

A unicast stream that watches its receiver (`anyway send --dest`, see
[COMMAND.md](COMMAND.md#is-the-receiver-still-there-unicast---dest)) goes by
signs that nobody signs. What a stranger can do with it:

- **Who cannot read the traffic** can write no report that counts, so can
  neither hold a stream nor end it with reports. But he can end one whose receiver
  sends no reports, with forged "port unreachable" from the receiver's
  address: he has to go through the sender's ports, and it lasts as long as he
  goes on and up to a minute after. One who knows the port needs only a packet
  or two a minute. Packets forged to the receiver's port for reports (the stream's
  plus one) can slow its first report down. A flood of some 100,000 packets a
  second to that port, or to the sender's, can drown the reports; pings then
  carry the stream, and where they do not pass it stops for some seconds.
- **Who can read the traffic**, or answer ARP or pings in the receiver's place, can
  do all of it: end a stream, or hold one that nobody receives.
- **As a reflector** neither end is of use: the sender sends to the receiver's
  address only. The receiver reports to the stream's source; when its
  description names no source and nothing came yet, it answers whoever sends it
  a report, a datagram no longer for each, one a second at most.

What it does not stop: a forged Announce of a better leader will be
followed, and forged audio sent to a stream's address will be played. Do
not run it on an untrusted or public network. The readers, the limits and
what a hostile host can still do are in
[robustness.md](robustness.md). Security reports: see
[SECURITY.md](../SECURITY.md).
