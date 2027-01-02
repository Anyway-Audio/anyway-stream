<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The `anyway` command

A reference for every subcommand, flag, default and exit code of the
`anyway` command (crate `anyway-cli`), version 0.1.0-beta.19.

**The flags are not frozen during beta.** By the owner's ruling of
2026-12-16 they may change in any beta, each time with a note in the
[CHANGELOG](../CHANGELOG.md), and they freeze at 1.0
([stability.md](stability.md)). The text the command prints is not frozen
at any stage.

This page was written from the program's argument definitions
(`tools/anyway-cli/src/main.rs`) and its `--help`. Nothing in CI checks
that the two agree. If they differ, `anyway --help` is right.

## What goes on the network, and PTP in particular

Marked **PTP** below are the flags that change what the command sends or
serves as PTP (IEEE 1588), which other machines on the network will act on.
Read them before running the command on a network that carries live audio.

* PTP is sent to multicast group 224.0.1.129, UDP ports 319 (event:
  Sync, Delay_Req) and 320 (general: Announce, Follow_Up). With the peer
  delay mechanism (`--ptp-delay-mechanism p2p`, or `--ptp-profile
  1588-p2p`) Pdelay_Req, Pdelay_Resp (319) and Pdelay_Resp_Follow_Up
  (320) go to 224.0.0.107 instead of Delay_Req, leader and follower
  alike, and the command answers every Pdelay_Req it hears.
* A command that follows PTP (`ptp`, `receive` of a stream that names a
  PTP clock, `send` without `--free-run`, `card`) **sends Delay_Req** to
  the leader it follows.
* **By default these commands can also serve time, and the best clock
  leads.** A command that can serve listens 6 s (three Announce
  intervals); then, on a wired link only, it serves whenever its clock is
  the best on the network by PTP's best timeTransmitter clock algorithm (IEEE
  1588-2019 9.3), and follows any better one. It announces priority1 250,
  priority2 128 and its true quality: clockClass 248 (no outside time
  reference), clockAccuracy unknown (0xFE), and offsetScaledLogVariance
  not computed (0xFFFF) until it has followed a better clock for half a
  minute, then its steadiness as measured against it (see the CHANGELOG,
  "PTP, this machine's steadiness"). A computer's software-timestamped,
  free-running clock
  is not more accurate than a device's hardware clock, so it announces
  priority1 250. The algorithm compares priority1 first: a clock at 250
  ranks behind any clock announcing 249 or less (the Dante AVIO measured
  on our bench announces 249, see "Clocks with Dante gear" below; a
  GPS-locked grandmaster left at the default 128), and leads any clock
  announcing 251 to 255 (a clock of last resort, at 255, included). At
  250, the quality decides, then priority2, then the identity: a device
  at 250 with a better class, accuracy, variance or priority2 leads, one
  stating no better quality (variance 0xFFFF against a computer's
  measured one) follows; among computers running Anyway, the steadier as
  measured against a better clock, then the lower identity. A device
  announcing 251 or more is led by a computer. All of this is simulated
  in the library's tests; only the AVIO has been measured, and no
  computer has served beside it on the bench yet. Pass `--no-serve` to
  only follow. `--grandmaster` instead serves at `--priority1` (default
  250, priority2 128) with an identity from the network card. None of
  them serves on a wifi link or a link of unknown kind. The exact rules
  are in the table below.
  (From 0.1.0-alpha.5 to 0.1.0-beta.3 they served only as a
  clock of last resort, priority 255, and `card` only with
  `--grandmaster`.)
* `discover`, `interfaces`, `devices` and `doctor` never send PTP
  (`doctor --stamp-test` does, on a domain nobody uses). `send
  --free-run` sends none either.

| Command and flags | With a leader heard | With no leader heard | Errors |
|---|---|---|---|
| `ptp` | follows a better clock (sends Delay_Req); serves if its own is better | after 6 s serves, domain `--domain` (default 0), if wired | none: it reports and goes on |
| `ptp --no-serve` | follows | listens, never serves | none |
| `ptp --grandmaster` | follows if the leader is better at `--priority1`, else serves | after 6 s serves at `--priority1`, if wired | none |
| `ptp --ptp-profile st2059-2` | follows | listens, never serves (`--no-serve` is implied) | `--grandmaster` is refused; a domain over 127 is refused under every profile |
| `send` | follows a better clock, else serves | after 6 s serves, if wired, and the stream goes out on that time | on wifi or an unknown link: after 15 s, no time, error |
| `send --no-serve` | follows | listens 15 s, then stops with an error that names `--grandmaster` and `--free-run` | yes, as stated |
| `send --grandmaster` | follows if better | after 6 s serves at `--priority1`, if wired | on wifi or unknown: as `send` |
| `send --ptp-profile st2059-2` | follows | error after 15 s, as `--no-serve` | yes |
| `send --free-run` | no PTP is started | no PTP is started | none |
| `receive` (stream names a PTP clock, no `--stream-clock`, media clock derived from the reference) | follows a better clock, else serves | after 6 s serves, **on the domain written in the stream's description, not `--domain`** (when it names one), if wired | none: it waits up to 15 s for a time, then goes on |
| `receive --no-serve` or `--ptp-profile st2059-2` | follows | listens, never serves | none |
| `receive` with `--stream-clock`, a stream that names no PTP clock, or a media clock that is the sender's own (`mediaclk:sender`) | no PTP is started | no PTP is started | none |
| `record` | as `receive`, for the streams that name the domain most of them name | as `receive` | none |
| `card` (macOS) | follows a better clock, else serves | after 6 s serves, if wired | `--ptp-profile st2059-2` refused |
| `card --no-serve` | follows | listens, never serves; sends wait 15 s for a lock, then stop with an error | yes, as stated |

Where each rule is in the code: serving by quality is `serve_by_quality`
unless `--no-serve` (`ptp_config` in `tools/anyway-cli/src/main.rs`; for
`card`, `BridgeConfig::serve_by_quality` in `anyway-card-bridge`); ST 2059-2
forces follow-only (`ptp_config_with_profile` in `main.rs`); the 6 s
listen is `LISTEN_NS` (`crates/anyway-stream/src/ordinary_clock.rs`);
`send` waits 15 s for a time and errors (`send` and `wait_for_lock` in
`main.rs`); `receive` starts PTP only under the three conditions above,
takes the domain from the description, and does not stop when the 15 s
wait ends (`receive` in `main.rs`).
* Other traffic: `send` sends the stream's RTP to its group (UDP, `--port`)
  and announces it over SAP to 239.255.255.255 port 9875 (not for a
  unicast `--dest`). To a unicast `--dest` it also sends RTCP to the port
  after `--port` and a ping, each about every 5 s (to a group RTCP only with
  `--rtcp all`); `receive` sends the sender
  of a unicast stream an RTCP report as often (`--rtcp off` and `--keep-alive
  off` end each). `discover` and `receive` by name send multicast DNS
  queries to 224.0.0.251 port 5353, or, with `--dns-domain`, unicast DNS
  and RTSP to the addresses the DNS server gives.
  `doctor` joins the test group 239.255.65.68 and sends it one small UDP
  packet a second (port 50867, time to live 1, marked DSCP 34), joins
  the PTP, SAP and multicast DNS groups to listen, and asks for RAVENNA
  sessions as `discover` does; the rest of what it does is listening,
  unless `--stamp-test` is given.

Usage: `anyway-stream [OPTIONS] <COMMAND>`. The options of the next section may
come before or after the subcommand.

### Clocks with Dante gear

Measured on our bench (`docs/hardware-testing.md`): a Dante AVIO in
AES67 mode announces priority1 249, priority2 120, clockClass 248 and
clockAccuracy unknown, the same quality as a computer. The best timeTransmitter
clock algorithm compares priority1 first (IEEE 1588-2019 9.3.4), so an
Anyway clock at 250 ranks behind such a unit, and the unit leads; the
computers follow it (simulated in the library's tests; not yet tried on
the bench with a computer serving). A disciplined grandmaster left at
the default 128, such as a GPS-locked appliance, ranks ahead of both: at
128 against 249 it leads the Dante unit on priority1 alone, whatever
its quality (also simulated, not yet tried on the bench). Only those
AVIOs have been seen; other Dante devices, and what a unit set as
Preferred Leader in Dante Controller announces, have not been measured.
`--grandmaster --priority1 248` or less would put a computer ahead of
such a unit: do so only on purpose.

## Trying it against hardware

Use a wired interface on the same switch as the devices (`anyway interfaces`
lists addresses; pass one with `--interface`). Dante devices need AES67 mode
switched on in Dante Controller.

### PTP version 2.1, and 2.0 for older gear

Every PTP message they send is PTP version 2.1 (IEEE 1588-2019:
minorVersionPTP 1, controlField 0); each command says so as it starts
(`PTP: sends version 2.1 (IEEE 1588-2019) ...`) and when it serves
(`PTP grandmaster (this machine) <id> (v2.1)`). Messages of version 2.0
(IEEE 1588-2008) and 2.1 are both heard, as IEEE 1588-2019 19.2 asks, and
the best clock leads whatever its version, which the library's tests
simulate with Anyway clocks sending 2.0 and 2.1, both ways round (they
do not exercise other makers' 2008 parsers). A 2008-only device has
followed our 2.1 messages with the 2008 controlField values. With
controlField 0, only our Delay_Req path to a 2008-only device is to be
tried (it has not run yet); a 2008-only device following our Sync,
Follow_Up and Announce with controlField 0 is untried. For older gear that drops 2.1 messages,
`--ptp-minor-version 0` (or `ptp_minor_version = 0` in `PtpConfig`,
`PtpOptions` or the card bridge's `BridgeConfig`) sends 2.0 with the
2008 edition's header values. The follower shows the version of the
leader it follows, `(v2.0)` or `(v2.1)`. (Up to 0.1.0-beta.4, `card`,
the card bridge and `PtpService::start` sent 2.0.)

### Following an SMPTE ST 2059-2 grandmaster

Under an SMPTE ST 2059-2 grandmaster, `--ptp-profile st2059-2` (for
`ptp`, `receive` and `send`; the default is `aes67`) follows by that
profile: domain 127 unless `--domain` says otherwise (0 to 127 only), a
leader qualified by two Announces within four of its intervals before it
is followed, and dropped three to four of its stated Announce intervals
after its last Announce (three, and a random part of up to one, as IEEE
1588-2019 9.2.6.12 asks; log -3 to +1 taken as stated, no 6 s floor; a
shorter interval than the one held, or than the 1 s default for a leader
just followed, only once stated in every Announce for a whole time-out).
It only
follows: `--grandmaster` is refused, and it never serves when alone.
Delay_Req goes, on average, no faster than the leader allows and at most
8 a second, as under AES67. Its limits: tried only in simulation and on loopback
against this program's own clock; no ST 2059-2 grandmaster has been
tried, and the profile's synchronization metadata TLV is not read. PTP
management messages are answered under every profile (read-only; see
[how-it-works.md](how-it-works.md#ptp-management)).

```
target/release/anyway ptp --ptp-profile st2059-2     # follow an ST 2059-2 grandmaster in domain 127
```

### AES67's own default values

The commands' PTP defaults depart from AES67 Annex A in three values,
on purpose: priority1 250 rather than 128, an Announce every second
rather than every 2 s, and a leader dropped after four of its Announce
intervals (never under 6 s) rather than three.
`--aes67-defaults` (for `ptp`, `receive` and `send`) uses Annex A's
values instead: priority1 128, also when serving by quality, so this
machine competes with devices left at their defaults on quality and
identity; an Announce every 2 s; a leader dropped three of its stated
intervals after its last, plus a random part of up to one. The
departures and the measured lock times are in
[how-it-works.md](how-it-works.md#ptp-where-the-defaults-depart-from-aes67-and-ieee-1588).

```
target/release/anyway ptp --aes67-defaults     # follow and serve with AES67 Annex A's values
```

### From a build in the clone

The same commands run from `target/release/` after `cargo build --release`:

```
cargo build --release
target/release/anyway discover                      # streams announced over SAP or listed by RAVENNA devices
target/release/anyway ptp                           # follow the grandmaster
target/release/anyway receive "name" --wav out.wav  # record a stream, report its health
target/release/anyway send                           # announce and send a 1 kHz tone
target/release/anyway devices                        # sound card inputs and outputs
target/release/anyway receive "name" --play          # play a stream on the default output
target/release/anyway send --input                   # send the default input
target/release/anyway send --grandmaster             # also serve the PTP clock if nothing better does
target/release/anyway card --send "Anyway Mac@1-2" --receive "name@3-4"   # streams on the Mac sound card (macOS)
```

On a network that keeps multicast down, streams can be found without it:

```
target/release/anyway discover --dns-domain audio.example.com         # ask the DNS server for the sessions in a domain
target/release/anyway receive "name" --dns-domain audio.example.com   # the same, then receive one
target/release/anyway receive --rtsp rtsp://192.0.2.20/by-name/Mix    # no searching: ask the device itself
target/release/anyway receive --sdp stream.sdp                        # no network at all: a description on file
```

## Options for every subcommand

| Flag | Default | Meaning |
|---|---|---|
| `--interface <ADDR\|NAME>` | the first interface with an IPv4 address; the command says which | The interface to use, by its IPv4 address or by its name such as `eth0` (then its first IPv4 address). `anyway interfaces` lists them. |
| `--domain <N>` | 0; 127 with `--ptp-profile st2059-2` | **PTP.** PTP domain, 0 to 127 (128 to 255 are reserved by IEEE 1588-2019 7.1.4 and refused). Domain 0 is where AES67 devices usually are. **By default, without `--no-serve`, a wired machine serves whenever its clock is the best on the network** (priority1 250, its true quality: see above). `receive` uses the domain in the stream's description instead, and stops with the reason if that domain is 128 or more. |
| `--grandmaster` | off | **PTP, serves time.** Serve as PTP grandmaster at `--priority1` when no better clock is on the network, on a wired link only, with an identity from the network card (the same each run). With `--priority1` 249 or less, taking over from any clock already serving steps the network's time to this machine's own. Without it, the command still serves whenever its clock is the best on the network, at priority1 250 (behind any clock announcing 249 or less, such as the Dante AVIO measured on our bench; simulated) with its true quality, on a wired link only. Conflicts with `--no-serve`. |
| `--no-serve` | off | **PTP.** Follow PTP only; never serve time, even when no leader is heard. For every command that runs PTP, `card` included. Conflicts with `--grandmaster`. |
| `--priority1 <N>` | 250; 128 with `--aes67-defaults`, `--conformance strict` and `--ptp-profile 1588-e2e` or `1588-p2p` | **PTP.** Election priority (0 to 255) when `--grandmaster` is given. Lower wins. The default is a computer's: behind a Dante unit (249) and any device left at 128. 248 or less leads a Dante unit; 127 or less leads devices at 128 whatever their quality. |
| `--priority2 <N>` | 128 | **PTP.** 0 to 255, for `ptp`, `receive` and `send` (IEEE 1588-2019 7.6.2.4): ranks clocks alike in priority1 and quality; lower wins. With `--ptp-profile st2059-2`, which only follows, it and `--priority1` are what the data sets say and weigh nothing. |
| `--ptp-minor-version <0\|1>` | 1 | **PTP.** Minor version written in every PTP message sent, by every command that runs PTP (`ptp`, `receive`, `send`, `card`). 1 is IEEE 1588-2019 (PTP 2.1): header octet 1 is 0x12 and controlField is 0. 0 is IEEE 1588-2008 (PTP 2.0): octet 1 is 0x02 and controlField has the 2008 values, for older gear that drops 2.1. Messages of either are accepted whatever this is, and the best clock leads whatever its version. Each command says which it sends as it starts (`PTP: sends version 2.1 (IEEE 1588-2019) ...`), and the grandmaster line says it too: `PTP grandmaster (this machine) <id> (v2.1)`. `card` wrote 2.0 and refused 1 up to 0.1.0-beta.4. |
| `--clock-id <ID>` | made from the network card's hardware address and the domain whenever this clock may serve (the next lasting one if another program here holds it): an ELI on the Administrator CID 3A-A3-F8 that does not show the address, keyed with this machine's ID (`/etc/machine-id`, the Mac's hardware UUID, Windows' `MachineGuid`), so that every account and service gets the same one. With no such ID, keyed with a secret kept for the account (`clock-identity.key` in its state directory: `$XDG_STATE_HOME/anyway` or `~/.local/state/anyway`, `~/Library/Application Support/anyway`, `%LOCALAPPDATA%\anyway`), and with neither, with a key everybody knows. `anyway ptp` says which. Made up for the run, at random, only when the system gives no card address, or the clock only follows. **Changed in this release**: every identity differs from the one before | **PTP.** This machine's PTP clock identity as eight hex bytes, for example `02-00-00-FF-FE-00-00-01`. Set it to run clocks that cannot see each other's lock files (other users, containers, a service with a private temp directory). **In a container** give it, or mount the host's `/etc/machine-id` read-only: most images have no machine ID, and a secret kept inside the container goes with it, so the clock would be a new one at each start. A container with a network card of its own whose address changes at each start needs `--clock-id` in any case. |
| `--ptp-profile <aes67\|st2059-2\|1588-e2e\|1588-p2p>` | `aes67` | **PTP.** The profile to follow by, for `ptp`, `receive` and `send` (`card` refuses the others). `st2059-2` is SMPTE ST 2059-2: follow only (`--grandmaster` is refused), domain 127 by default, and the leader is dropped 3 of its stated Announce intervals after its last Announce. It has been tried on loopback only, not against an ST 2059-2 grandmaster. `1588-e2e` and `1588-p2p` are IEEE 1588-2008's default profiles (J.3, J.4) at their defaults: domain 0, a Sync a second, Announces every 2 s, receipt time-out 3, priority1 128, and the delay request-response or the peer delay mechanism; see [how-it-works.md](how-it-works.md#ptps-two-delay-mechanisms-delay-request-response-and-peer-delay). |
| `--ptp-delay-mechanism <e2e\|p2p>` | `e2e` (`p2p` under `1588-p2p`) | **PTP.** For `ptp`, `receive` and `send` (`card` refuses it): how the path delay is measured. `e2e` sends Delay_Req to the leader; `p2p` measures the link to the peer with Pdelay_Req to 224.0.0.107, answers the peer's Pdelay_Req whether following or serving, and answers no Delay_Req. Every device on a link must use the same one: a `p2p` follower of an `e2e` leader never locks. |
| `--ptp-pdelay-interval <LOG>` | 0; the Sync interval with `st2059-2` | **PTP.** With `p2p`: a Pdelay_Req every 2^LOG seconds, 0 (every second) to 5 (every 32 s), portDS.logMinPdelayReqInterval (IEEE 1588-2008 J.4.2, AES67-2023 Table A.1). With `st2059-2`: the Sync interval to 5 more, so -3 to 2 unless `--ptp-sync-interval` is given (6.5.2). |
| `--ptp-announce-interval <LOG>` | the profile's | **PTP.** Announces every 2^LOG seconds when serving, 0 to 4, under `aes67` (AES67-2018 A.2.2) and `1588-e2e` or `1588-p2p` (J.3.2, J.4.2); with `st2059-2`, which only follows, -3 to 1: what its data sets say, and what strict counts time-outs in. |
| `--ptp-sync-interval <LOG>` | the profile's | **PTP.** Syncs every 2^LOG seconds when serving: -4 to 1 under `aes67`, -1 to 1 under `1588-e2e` or `1588-p2p`. With `st2059-2`, -7 to -1, as `--ptp-announce-interval`. |
| `--ptp-delay-req-interval <LOG>` | the profile's | **PTP.** The Delay_Req interval stated to followers when serving (logMinDelayReqInterval): -3 to 5, and from the Sync interval to 5 more, under `aes67`; 0 to 5 under `1588-e2e` or `1588-p2p`. |
| `--ptp-announce-timeout <N>` | the profile's | **PTP.** A leader is lost N of its Announce intervals after its last, and the command listens N of its own (at least 6 s) before it serves (announceReceiptTimeout), 2 to 10. |
| `--conformance <SPEC>` | `anyway` | How closely to keep to the standards, for every command: a level for all (`anyway` or `strict`), then overrides by standard (`aes67=strict`) or by departure (`ptp.serve-hold=on`), comma-separated. Overrides alone are over the default: `--conformance aes67=strict` makes AES67 strict, with IEEE 1588 that it builds on, and leaves the rest as it is (the same as `anyway,aes67=strict`); each standard can be made strict so. For `st2059-2` or a standard of ST 2110 give `--ptp-profile st2059-2` too: the PTP profile is a choice of its own, and without it PTP goes on under the AES67 profile (a warning at the start says so, under plain `strict` as well). Where a standard is strict and one it builds on is set to `anyway` (`--conformance aes67=strict,ptp=anyway`), a line and the status line say that it departs there. Under `strict`: the PTP election is IEEE 1588's (no follow-first, no serve hold, no wait for a second worse Announce), PTP runs with AES67 Annex A's default values (as `--aes67-defaults`), `send` says TSMODE and TSDELAY (not with `--card`), `receive --sync-failure` defaults to `report` and a stream that names PTP is not played without a lock (15 s, then an error), `send` skips a packet that would leave later than AES67-2023 7.5 allows (17 packet times, or 17 ms if less) instead of sending it late, `send` and `card` refuse a stream whose packets are larger than the interface takes (its MTU; SMPTE ST 2110-10 clause 6.3) instead of sending it in fragments with a warning, and a flag that departs (`--ptp-max-step`, `--ptp-management off`, `--name-grandmaster`, `--stream-clock`, `--free-run`, `--sync-failure retime`, `ptp sys` and its `--ptp-allowed-grandmaster`) is refused with exit status 2 and the override that allows it. `--ptp-delay-mechanism p2p` is taken, as AES67-2023 A.2.3 has it as an option, and the status line names it. When given, a status line says the setting, the departures in force and those strict cannot turn off yet. See [conformance/README.md](conformance/README.md) for each departure, its clause and its switch; the design of the setting is in Anyway Base, [docs/design/conformance.md](https://github.com/Anyway-Audio/anyway-base/blob/main/docs/design/conformance.md). |
| `--aes67-defaults` | off | **Deprecated**: `--conformance anyway,aes67.priority1=off,aes67.announce-interval=off,aes67.announce-timeout=off,ptp.foreign-window-floor=off`, said as a warning. **PTP.** AES67 Annex A's exact default values, for `ptp`, `receive` and `send` (`card` and `--ptp-profile st2059-2` refuse it): priority1 128 (also when serving by quality), Announces every 2 s, a leader dropped 3 of its stated Announce intervals after its last plus a random part of up to one (no 6 s floor), domain 0. Without it: priority1 250, Announces every second, a leader dropped 4 intervals (at least 6 s) after its last plus the random part. See [how-it-works.md](how-it-works.md#ptp-where-the-defaults-depart-from-aes67-and-ieee-1588). |
| `--ptp-management <on\|off>` | `on` | **PTP.** Answer PTP management messages, for `ptp`, `receive` and `send` (`card` refuses `off`). Read-only: data sets and the clock description are given, everything else (every SET and COMMAND but NULL_MANAGEMENT's, which changes nothing) is refused; answers go by unicast to the asker's address and port and are rate-limited. `off` for a network that blocks PTP management. See [how-it-works.md](how-it-works.md#ptp-management). |
| `--ptp-on-link-only` | off | **PTP, receive side.** For `ptp`, `receive` and `send`: hear PTP only from addresses on the subnets of the interface's own addresses, or link-local ones. By default a leader routed from another subnet is heard. PTP that came in on another interface is never heard, with or without this. |
| `--ptp-unicast-leader <ADDR>` | none | **PTP, by address.** For `ptp`, `receive` and `send`: follow the clock at this address, on a network that passes no multicast. Up to 8 times, for a choice of clocks. This machine then gives no time to others, and no other PTP program may run beside it. See [how-it-works.md](how-it-works.md#ptp-by-address). |
| `--ptp-unicast-serve` | off | **PTP, by address.** For `ptp`, `receive` and `send`: while this machine's clock leads, give its time to machines that ask for it by address: those on its own subnet (up to 64), and those listed. Its multicast goes on beside it. No other PTP program may run on this machine. See [how-it-works.md](how-it-works.md#ptp-by-address). |
| `--ptp-unicast-client <ADDR>` | none | **PTP, by address.** With `--ptp-unicast-serve`: serve the machine at this address too, beyond this machine's own subnet. Up to 32 times. |
| `--ptp-max-step <MS>` | off | **PTP, step guard.** For `ptp`, `receive` and `send`: while the grandmaster followed stays the same, a jump in its time of more than this many milliseconds (1 to 3 600 000) is not followed. The time held runs on at the leader's rate, and the command says `PTP: grandmaster <id>'s time jumped by ...; held, not followed`. The step is followed again if the leader's time comes back within the limit, or when the grandmaster changes; to follow it otherwise, restart the command. Off by default, because a real grandmaster's step must be followed. A guard against a delay or replay attack (SMPTE ER 1009 5.12); see [trust-and-the-network.md](trust-and-the-network.md). |
| `--ptp-hardware-timestamps <auto\|off\|required>` | `auto` | **PTP, timestamps.** For every command that runs PTP, on Linux: use the network card's own stamps of PTP event messages where it has a PTP hardware clock (`ethtool -T` shows one: the Raspberry Pi 5, CM4 and CM5 built-in ports, Intel i210 and i226). The card must be set up to stamp, which needs `cap_net_admin` unless it is set up already (by ptp4l, or `hwstamp_ctl -i IFACE -t 1 -r 1`), and its clock `/dev/ptpN` must be readable. The card is asked to stamp every packet, as some cards (the Raspberry Pi 5's) pass over PTP 2.1 under a filter of "PTP version 2"; a setting that is on already is kept, and widened to every packet only when 8 Syncs of the leader in a row come unstamped (or, leading, 8 Delay_Reqs of one PTP version); a card that then stamps nothing is set to PTP's filter, or back. A follower whose Delay_Reqs the card passes over all the same is answered with software stamps, with `required` not at all, and the others keep the card's. If the card was set by hand with `-r 12`, as this page once advised, and `anyway` has no `cap_net_admin`, set it again with `-r 1`. It is put back as it was when `anyway` ends, unless another program changed it or a program that may use it started meanwhile; killed (SIGKILL), it is left on. `auto` falls back to software stamps and says why, as it starts (`PTP: software timestamps: ...`) or while it runs, when the card does not stamp the leader's Syncs or its clock cannot be read any more; `required` does not start without them, and says so when they fail later; `off` never uses them. On macOS, Windows and other systems, software stamps always. |
| `--ptp-steer-card-clock` | off | **PTP, timestamps.** With hardware stamps, steer the card's clock to the time followed (a PI servo; never by a single message) and take the media clock from it once it is held there. Needs write access to `/dev/ptpN`. Not while ptp4l or phc2sys steers the same clock. |
| `--dns-domain <DOMAIN>` | off (multicast discovery) | Find streams by asking a DNS server for the RAVENNA sessions of this domain. SAP and multicast DNS are then not used. |
| `--dns-server <ADDR[:PORT]>` | the server this machine uses | The DNS server to ask. Needs `--dns-domain`. |
| `-h`, `--help` | | Print help. |
| `-V`, `--version` | | Print the version (top level only). |

The global options mean nothing to `interfaces` and `devices`, which
read none of them. `discover` reads `--interface`, `--dns-domain` and
`--dns-server` only; `doctor` reads those and `--domain`; `ptp query`
reads `--interface` and `--domain` only.

## `anyway interfaces`

Lists the network interfaces that can be used, one per line: name,
IPv4 address, and the link as one word: `wired`, `wifi` or `unknown`. No
other flag.

## `anyway devices`

Lists the sound card inputs and outputs. No other flag.

## `anyway discover`

Lists the streams announced on the network (SAP and multicast DNS, or DNS
with `--dns-domain`). Streams it cannot read are listed marked `!` with the
reason; one in an encoding this build does not read says so with the
name it was given (`left out: encoding "L32" is one this build cannot
read`). A stream outside AES67 is labelled after where it is from:
`[F32 (Anyway Stream only)]` for Anyway Stream's float, which other makers' gear
refuses, and `[L20 (not AES67)]`. `receive` and `card` say the same of
such a stream when they start on it.

| Flag | Default | Meaning |
|---|---|---|
| `--seconds <N>` | 35 | How long to listen, in seconds of real time (machine sleep counts). Devices repeat announcements about every 30 s. |

## `anyway ptp`

Follows the PTP grandmaster and reports how well. It serves time when
allowed to (see `--grandmaster`, `--no-serve`).

| Flag | Default | Meaning |
|---|---|---|
| `--seconds <N>` | until Ctrl-C | Stop after this many seconds of real time. |
| `--measure` | off | Also print one line a second of `key=value` measurements for a script: `stamping` (`hardware`, `kernel` or `software`), `offset_ns` (the last Sync from the time followed), `delay_ns`, `jitter_ns`, `drift_ppm`, `time_error_ns` (how far off the time may be, by the Syncs and the Delay_Reqs; not in it: half of what one direction always takes longer than the other, which nothing shows), `last_delay_ns` (as measured, below zero too) and `negative_delays`, how departures were stamped (`tx_card`, `tx_kernel`, `tx_middle`, `tx_dropped`, and `tx_uncertainty_ns` for those taken at the middle), `minus_system_tai_ns` (the time given less the system's own), and with hardware stamps the card's (`card_offset_ns`, `card_freq_ppb`, `tx_missed`, `rx_unstamped`, `cross_window_ns`, ...). `-` where there is no value. |
| `--lead-on <ADDR>` | off | Give this network's time to another one, by the interface with this address; given again, to several, up to 8, that all have one time: see [One clock for two networks](how-it-works.md#one-clock-for-two-networks). Nothing heard there reaches the clock here. Refused on Wi-Fi, on a link not known to be wired, in the same subnet as this or another one, with `--ptp-profile st2059-2`, with PTP by address and under `--conformance strict`. `--ptp-on-link-only` holds there too. The other networks are served end to end (E2E) only, whatever `--ptp-delay-mechanism` says of the first, with an Announce every second and 8 Syncs a second whatever the interval flags say: a device there that is set to P2P does not lock. While it gives time, what is asked by unicast at that interface goes to it and not to another PTP program there. It says on standard output what it does and why; answer its questions with `yes` or `no` on standard input. With several networks it prints a line for each whenever one changes, a question about this network's clock is one for all of them, and where more than one thing is asked the answer names the network: `yes 192.0.2.5`. A `yes` is to the question as it was printed. It is printed again after an hour, and when a jump is another one: twice as large, a second away or in the other direction. Nobody has to answer for the sound to go on: the networks keep the last good time together meanwhile. When standard input is closed it says so. An address that no interface has yet stops nothing: the network is joined once it is there. In the background of a terminal it goes on and reads no answers until it is in front again. Look first with `anyway ptp-look`. Linux so far. |
| `--lead-ask` | off | With `--lead-on`: ask before the time of the networks led jumps by more than 1 ms, after the first time; also when it is not known by how much, as after a restart in a network where no clock is heard. Without it a jump goes on by itself after 16 s, but for two cases that are asked about all the same: this network's clock came back worse than it was, and the third jump within 10 minutes. |
| `--lead-unattended` | off | With `--lead-on`, for a machine that nobody attends: those two go on by themselves too, instead of holding the last good time until somebody answers. Not with `--lead-ask`. |

## `anyway ptp status`

What the PTP clocks of Anyway that run on this computer are doing, whether they
are ready, and why not: the clock of `ptp`, `ptp sys`, `receive`, `send` and
`link --ptp`. It asks nothing on the network and needs no special rights.

```
Locked. It follows the clock 00-1D-C1-FF-FE-00-00-01, its leader, in PTP domain 0.
The leader's last time message was 3 µs off this clock. That is agreement with the leader, not accuracy: whether the leader is right does not show here.
A message takes 48 µs from the leader to here.
The network card notes when messages come and go: the most exact way.
Ready for audio: yes. Time of day: this command does not set the computer's clock.
```

```
This computer gives the time itself in PTP domain 0.
Ready for audio: no. Time of day: this command does not set the computer's clock.
! The clock 00-1D-C1-FF-FE-00-00-01 gives the time in domain 1, and this computer gives it in domain 0. Devices in the two domains do not run in step.
  Start this clock again with --domain 1, and leave the devices as they are. Only if this computer is meant to give the time to others in its own domain, start it with --grandmaster instead.
```

A line that begins with `!` says what stops it, one with `-` what is good to
know; the line below each says what to do.

| Word | Means |
|---|---|
| Leader | The clock that gives the time (also: grandmaster). All others follow it. |
| Follows | This computer has chosen a leader and listens to it. |
| Locked | It has measured enough of the leader's messages to give its time. |
| Domain | A number from 0 to 127. Only clocks with the same number hear each other. |
| Sync, Follow_Up, Announce | The leader's messages: when it is (the first two), and that it leads. |
| PTP time (TAI) | The time PTP counts in: without leap seconds, 37 s ahead of UTC. |

| Flag | Default | Meaning |
|---|---|---|
| `--for <audio\|time-of-day>` | what the clock is there for: the time of day for `ptp sys` that steers, audio for all others | Ready for what. The two are different questions: a leader with a wrong date is ready for audio, as every device follows the same clock, and not for the time of day. |
| `--wait <SECONDS>` | off | Wait until ready, this long at most, then say how it is. Also waits for a clock that is not started yet. |
| `--steady <SECONDS>` | 2 | How long everything must have held without a break. A lock that turns out to be a false one is found out within 16 s: `--steady 16` rules that out. |
| `--leader <ID\|any>` | none | Ready only while following this grandmaster, or any: not while this computer gives the time itself. Without it a clock that leads because it heard no other is ready, and it is said (`leads_alone`). |
| `--watch` | off | Print each change until stopped; with `--json` one object a line. |
| `--json` | off | One JSON object. What is not known is `null`, never 0. Names are only ever added; `schema` rises if one goes. |
| `--metrics` | off | Prometheus text, for node_exporter's text folder. It names no clock. |

`--interface` and `--domain` choose among several clocks. Exit status: 0 ready,
1 no clock runs here or one does not answer, 2 the options were refused, 3 a
clock runs and is not ready (also when `--wait` ran out). With several clocks it
is the worst one.

**Ready for audio** asks for all of this, for `--steady` seconds: the clock is
locked, with at least 8 Syncs measured since; they scatter by 1 ms at most; the
way to the leader was measured in the last 128 s, and since the time or the way
last changed; no more than three Syncs in a row are missing (2 s at least; by the
rate they come at, if that is faster than the one stated); the interface has a
link, where the system says; and nobody else was heard sending in the leader's
name in the last 60 s. A clock that leads is ready only while the system takes
what it sends. **Ready for the time of day** only `ptp sys` can be: see
[ptp-sys.md](ptp-sys.md#is-it-ready).

**Ready is not "accurate".** It says that the clock agrees with its leader and
that nothing known speaks against it. A way that takes longer in one direction
than in the other shows in no message. "Was not heard" is not "there is none"
either: a shut firewall and an empty network look the same from here. And what
leaves this computer may still be held back behind it: a clock that leads cannot
see whether anybody hears it.

**With `--lead-on`** it shows each network led and what it gets, and a question
that waits for a person: what is in doubt, by how much the time would jump, for
how long it has been asked, who gets no time until then, and how to answer. The
command itself takes no answer. Where the standard input of `anyway ptp` is
closed, as in a service, nobody can type one: a restart of it counts as a yes to a
jump, and `--lead-unattended` makes it go on by itself. A question that is open
changes nothing of "ready", which is about this clock.

```
It leads other networks too:
  203.0.113.17    the first network's clock jumped by 5.0 s, and the other has the old time still
  203.0.113.33    gets no time from this computer until somebody answers
! The first network's clock came back worse than it was. The time at 203.0.113.17 would jump by 5.0 s, and what plays there may stop for a moment. Until then it keeps the last good time and plays on, also if nobody answers. Until you answer, this computer gives no time at 203.0.113.33. Go on?
  Asked for 3 h. Nobody can answer the program that runs: its standard input is closed. Stop it (process 4711) and start it again: that counts as yes. With --lead-unattended it goes on by itself from then on. To answer no, leave it as it is.
```

With `--json` these are `leads` and `questions`, with `--metrics`
`anyway_ptp_lead_gets_time` and `anyway_ptp_question_age_seconds`, for an alarm.

**How it works.** Each clock writes its state to a small file in memory on every
change and once a second, and the command reads it: nothing listens. A clock
that root runs writes to `/run/anyway` (Mac: `/var/run/anyway`), which everybody
on the computer may read: the identities and addresses of clocks, no audio. One
of a person's writes to their own `$XDG_RUNTIME_DIR/anyway` (Mac:
`~/Library/Caches/anyway`, Windows: `%LOCALAPPDATA%\anyway`). In a unit of systemd
use a folder of its own in there, `RuntimeDirectory=anyway/NAME`: systemd gives
the folder to the unit's user and removes it when the unit stops, so
`RuntimeDirectory=anyway` would take it from all the others. A clock that cannot
write says so once, tries again, and runs as ever. So you see your own clocks and
root's, not a container's or another user's. On Linux and a Mac a clock whose
process has ended is gone from the answer at once; one that hangs is found out
after 3 s, and until then the last answer stands.

**PTP straight over Ethernet and gPTP** cannot be followed, and are named when
they are heard and no leader is. The clock looks for them only if it may
(`CAP_NET_RAW`; Linux), else it says that this is not known; `sudo anyway doctor`
looks. Most switches do not pass gPTP on: of that only the device at the other
end of the cable is heard.

```
anyway ptp status --wait 60 && start-the-show     # when the clock is ready
anyway ptp status --leader any --wait 60          # ... and follows a device
anyway ptp status --json                          # for a program
```

The states are `locked`, `unsure` (it gives a time that may be off by
`time_error_ns`: ready for audio up to 1 ms, as streams go on and the time is put
right too slowly to be heard, and not ready for the time of day), `adjusting` (its time is still being moved to the leader's,
by 1 ms at most), `holding` (it runs on alone), `locking`, `listening`,
`no_leader`, `leading` and `no_network`. The codes of the reasons never change:

| Code | When |
|---|---|
| `interface_away`, `no_link`, `cannot_send` | The interface is not there, or the cable is out; the system refuses what the clock sends (a firewall, for what goes out). |
| `syncs_unstamped` | The leader's Syncs arrive, but without the network card's stamp, and are not used. |
| `stamps_gone`, `stamps_soft` | The network card does not stamp what the clock needs: it takes no other stamps, or the system's. |
| `no_leader`, `leads_alone`, `may_not_lead`, `not_allowed`, `other_domain`, `heard_not_followed` | Nobody to follow, and what is known of why. |
| `only_version_1`, `only_ethernet`, `only_gptp`, `ethernet_not_looked` | PTP is heard that this clock cannot follow, or that was not looked for. |
| `announce_no_sync`, `sync_no_announce`, `sync_no_follow_up`, `leader_silent` | A part of the leader's messages, or all of them, do not arrive. |
| `delay_unanswered`, `delay_old`, `way_not_measured_since`, `peer_unanswered`, `delay_way_differs_we_e2e`, `delay_way_may_differ`, `delay_way_differs_we_p2p`, `way_too_long` | The way to the leader cannot be measured, or not any more, or is over 10 ms. |
| `leader_copied`, `own_identity_used`, `two_leaders`, `another_program` | Two of something there should be one of. |
| `path_delay_changed` | The path delay to this leader changed and stayed changed. A note: the clock stays ready. See below. |
| `noisy`, `leader_moves`, `step_held` | The leader's time messages are uneven or late, or its time or the way to it moved. |
| `leader_1970`, `leader_37`, `leader_36`, `leader_off`, `utc_offset_wrong`, `time_not_compared` | The leader's date. Compared with this computer's clock only while that is kept to UTC by somebody else. |
| `time_not_vouched`, `time_scale_own`, `accuracy_not_said`, `utc_offset_not_known`, `step_refused`, `shared_clock`, `date_not_checked`, `time_not_settled` | `ptp sys` only. |
| `asked_no_answer`, `asked_refused`, `asked_withdrawn`, `asked_wrong_rate` | PTP by address (`--ptp-unicast-leader`). |
| `still_listening`, `gathering`, `adjusting`, `time_settling` | It has just begun: wait. |
| `leader_here`, `card_settling`, `card_apart`, `card_refuses` | Only where the card's clock is set (`ptp audio`, `--ptp-steer-card-clock`): the leader is a program on this computer, whose messages no card stamps; the card's clock is not on the leader's time yet; it has not been for 15 s (longer with slow Syncs); the card refuses to be set. |
| `not_known_why` | It is not ready after 15 s (longer with a leader that sends slowly), and nothing is found to be wrong. |

**`path_delay_changed`: a possible time error.** PTP measures the mean of both
directions. If one direction alone becomes longer, the time is off by the whole
change of the mean; if both do alike, by nothing; the messages do not show which.
After about two minutes the clock is `locked` again either way, and
`time_error_ns` has nothing of it. So this stands beside "ready":

```
- Path delay to the leader 00-1D-C1-FF-FE-00-00-01: 21 µs before, 9.5 ms now, changed 133 s ago. Possible time error: up to 9.5 ms, if only one direction changed.
  Source: PTP mean path delay, which does not show the direction. Check the route, switches and load between here and the leader. Clears after 128 s at the old delay, with another leader, or on restart.
```

- *When.* The path delay in use is more than 50 µs and 4 times the usual scatter of
  the Syncs (or what they differ by from the one before, if that is less) from the one this leader was first locked to with (more where the system
  stamps no departure), for 16 s and at least three measurements, with the clock
  locked. Small changes add up: the delay compared with stays the same.
- *Until* it has been within half of that for 128 s without a break, another leader
  is followed, or the clock is started again. Time alone does not clear it.
- *Not seen*: a smaller change; one before the clock had been locked for 16 s; and one
  direction longer by as much as the other is shorter.
- With `--json` its `fields` are `leader`, `before_us`, `now_us`, `seconds` (since the
  change) and `error_us` (the largest error); with `--metrics` it is
  `anyway_ptp_reason{code="path_delay_changed"}` and
  `anyway_ptp_path_delay_change_error_seconds`. The state, `ready`, `--wait` and the
  exit status do not change.

## `anyway ptp audio`

Lets the clock in the network card follow the audio leader from every start of
the computer, for programs that read that clock: PipeWire's own AES67, and
Inferno. NTP keeps the time of day. Linux with systemd, and a wired card with a
clock, as in a Raspberry Pi 5. In full: [ptp-audio.md](ptp-audio.md).

| | |
|---|---|
| `anyway ptp audio` | Looks at the card, the leader and what is in the way, says what `on` would do, and changes nothing. With root it also listens for the leader (6 s or more; it sends nothing). Exit status 0, or 3 when something is in the way. |
| `sudo anyway ptp audio on` | Says the same, asks, sets it up, and waits up to a minute until the card's clock follows. `--yes` does not ask. Exit status 0 when it follows, 3 when it is set up and does not follow yet or something is in the way, 1 when it was not set up. Over a set-up that works, one that does not work leaves that as it was. |
| `anyway ptp audio status` | How it stands: the card's clock first, then in the words of `anyway ptp status`. Exit status 0 the card's clock follows, 3 not, 1 not set up or the service does not run. |
| `sudo anyway ptp audio off` | Takes back everything that `on` set up, also after an `on` that was broken off; one that hangs is ended. Exit status 0 when all is back. |

It takes `--interface` and `--domain`, and no other PTP option.

## `anyway ptp query [WHAT]...`

Asks PTP clocks for their data sets, as a PTP management node does
(IEEE 1588-2019 and 1588-2008 clause 15), and prints each clock's
answers: our own clocks, linuxptp's `ptp4l`, and any other clock that
answers management. Read-only: it sends a GET for each data set asked
and never a SET or COMMAND, and it serves no time and runs no PTP clock.
Reading domain 0 is fine; it asks `--domain` (default 0) through
`--interface`.

The GETs go to the PTP group 224.0.1.129, port 320, or with `--to` to one
clock's address. They are sent as PTP 2.0, which clocks of both editions
read, from a UDP port the system chooses: an answer by unicast comes back
to that port (IEEE 1588-2019 C.2, 1588-2008 D.2), so no privilege is
needed. A clock may answer to the group instead (1588-2019 15.2), and
linuxptp's `ptp4l` does, even to a GET sent to it alone (seen with
ptp4l 4.4 on loopback). So the command also listens on the group's port
320 when it can: on Linux that needs root or `CAP_NET_BIND_SERVICE` (as
`setcap cap_net_bind_service=ep` gives the binary). When it cannot, it
says so on standard error, and only answers sent back to its own port
(as Anyway Stream's clocks send them) are heard. On Windows it never
listens there: Windows cannot bind the group address, so the socket
would be bound to 0.0.0.0:320 and could take unicast messages meant for
a PTP engine on the same machine (management GETs, Delay_Resps). So on
Windows only answers sent back to the command's own port are heard, and
`ptp4l`'s are not.

Only an answer addressed to the command's own port identity (1588-2019
15.4.1.3), in the domain asked, carrying the sequenceId of one of its
GETs and that GET's managementId, is taken. Every answer heard within
`--timeout-ms` is printed, grouped by the clock that sent it (its
address, clock identity and PTP version) and under it by port (`port 1`;
a clock with several ports answers for each), each field named as the data set names it (`priority1`,
`grandmasterIdentity`, `portState`), enumerations with their names
(`0x06 (TIME_TRANSMITTER)`, `0xA0 (INTERNAL_OSCILLATOR)`), TimeIntervals in
nanoseconds. A refusal (MANAGEMENT_ERROR_STATUS) is printed as
`PRIORITY1: error NOT_SUPPORTED (0x0006)`, with its display text when it
has one. With no answer at all it prints `error: no clock answered ...`
and exits 1.

`WHAT` is one or more of `default`, `current`, `parent`,
`time-properties`, `port`, `clock-description` (or the standard's names,
`DEFAULT_DATA_SET` and so on) and `all`, the default: all six.

| Flag | Default | Meaning |
|---|---|---|
| `--to <ADDR[:PORT]>` | the group 224.0.1.129, port 320 | Ask one clock at this address, by unicast (port 320 unless given). |
| `--timeout-ms <MS>` | 1000 | How long to wait for answers after the GETs, 1 to 60 000. |
| `--json` | off | Print one JSON object on standard output: `to`, `domain`, `sourcePort`, `asked`, and `responders`, one per clock, each with `from`, `clockIdentity`, `version` and `ports`, each port with `portNumber` and `replies` (`data` with the fields, `error` with `id`, `name` and `display`, or `unread` in hex for one this command does not read). Enumerations are `{"value": N, "meaning": "..."}`, TimeIntervals numbers of nanoseconds. |

```
anyway ptp query                                   # every clock on domain 0, all six
anyway ptp query --to 192.0.2.20 default parent    # one clock, two data sets
anyway --domain 110 ptp query port --json          # domain 110, as JSON
```

## `anyway ptp-look --lead-on <ADDR>`

For a computer that stands in two networks: who leads in each, how far
the two times are apart, and which clock the second network would follow if
it were given the first's time. The first network is that of
`--interface`, the second that of the interface with the address
`--lead-on`. It listens for 6 s (up to 48 s for a clock that announces
seldom) and sends no PTP message. Linux so far.

| Flag | Default | Meaning |
|---|---|---|
| `--lead-on <ADDR>` | required | The address of the interface in the second network. |

```
anyway ptp-look --interface 192.0.2.5 --lead-on 198.51.100.5
```

## `anyway receive [STREAM]`

Receives a stream and reports its health. `STREAM` is part of the stream's
announced name. The description comes from the first of these that is
given: `--sdp`, then `--rtsp`, then the name. With none of the three the
command stops with an error.

| Flag | Default | Meaning |
|---|---|---|
| `--sdp <FILE>` | none | Read the stream's description from an SDP file. |
| `--rtsp <URL>` | none | Fetch the description from the device, with no searching: `rtsp://DEVICE/by-name/SESSION`. |
| `--wav <FILE>` | none | Record to this WAV file: 24-bit PCM, or 32-bit float for an F32 stream. |
| `--record-format <pcm24\|f32>` | f32 for an F32 stream, else pcm24 | What `--wav` holds. pcm24 is clipped at full scale; f32 keeps every sample as received. Float is format tag 3 for 1 or 2 channels; either format is `WAVE_FORMAT_EXTENSIBLE` above 2. A recording stops, saying so, at the last whole frame within 4 GiB, the most a WAV file holds. Needs `--wav`. |
| `--seconds <N>` | until Ctrl-C | Stop after this many seconds of real time. |
| `--link-offset-ms <MS>` | 10; when playing, what the sound card needs (its own measured delay, one block, and the resampler's look-ahead of 48 stream frames: 1.09 ms at 44.1 kHz, 1.00 ms at 48 kHz, 0.50 ms at 96 kHz; for a stream halved first, at about 1.84 times the card's rate or more: on a 44.1 or 48 kHz card 1.47 ms at 96 kHz, 1.54 ms at 192 kHz, 2.01 ms at 88.2 kHz, 2.08 ms at 176.4 kHz; on an 88.2 or 96 kHz card 0.57 ms at 192 kHz, 0.62 ms at 176.4 kHz) plus 5 and the packet's own length (6 for packets of 1 ms; 20 for a stream on two legs; 10 for every stream up to 0.1.0-beta.18), or plus 60 while timed from the stream's packets (from the start, or from a retime) | Delay from a sample's timestamp to its playout. 0 to 2000. Raised when playing if the card cannot meet it. The look-ahead was 32 frames up to 0.1.0-beta.2: 0.36 ms more at 44.1 kHz, 0.33 ms at 48 kHz and 0.17 ms at 96 kHz since. |
| `--play` | off | Play the stream on the default sound card output. |
| `--device <ID\|NAME>` | none | Play on this output: an id, or part of a name that fits one device (see `devices`). Implies playing. |
| `--stream-clock` | off | Time the stream from its own packets and ignore PTP. For Wi-Fi. The delay is steady but not tied to the network's clock. |
| `--hold-delay` | off | With `--stream-clock`, follow changes in the network's delay ten times more slowly. |
| `--sync-failure <retime\|report>` | retime | What to do when a stream timed by PTP turns out to have a sender whose clock is not this network's PTP time: its packets' transit by PTP drifts by more than 10 ppm (median of 30 s slopes over a full 120 s history) and has moved more than 2 ms (both thresholds provisional). It is said either way (`Sync failure: the sender's clock runs +x.x ppm from this network's PTP time; ...`). `retime` times it from its own packets from then on, with the stream clock that followed it all along (`Now reading the stream N ms behind its clock.`), until its sender gives a changed description; `report` leaves it timed by PTP. |
| `--card [NAME]` | off; `Anyway in` if given with no name | Make a PipeWire sound card that programs can record the stream from, clocked by the stream. Linux, in builds with the `pipewire` feature. Conflicts with `--play` and `--device`. The card asks for the stream's rate; when PipeWire's graph runs at another rate PipeWire resamples, and the status line says so. |
| `--card-cycle-ms <MS>` | 5 | With `--card`, the length of each cycle. 1 to 20. |
| `--secondary-interface <ADDR>` | `--interface` | For a stream sent twice (SMPTE ST 2022-7: an `a=group:DUP` in its description): the interface its second leg, and any later leg, comes in on. Without it every leg is received on `--interface` (two groups on one network). Each packet plays from whichever leg brings it first; see [st2022-7.md](st2022-7.md). Said unused for a stream sent once. |
| `--rtcp <on\|off>` | on | Tell the sender of a unicast stream about every 5 s that it is received (RTCP), so that it stops when this ends. Never for a multicast stream. It takes the port after the stream's; `off` leaves that to a program that does not share it. |
| `--primary-only` | off | For a stream sent twice: receive its first leg alone, as before. Conflicts with `--secondary-interface`. |
| `--redundancy-class <a\|b\|d>` | a | For a stream sent twice: the receiver class (ST 2022-7 clause 7), the largest difference between the legs' delays ridden through: `a` 10 ms, `b` 50 ms; `d` (150 µs) is taken as `a`, which meets it. The network is allowed the class's bound plus 10 ms (20 or 60 ms), fixed at the start: a leg failing never raises the delay. Class C is not received yet. |
| `--card-headroom` | off | Let samples beyond full scale through to a float sound card (`--play`, `--device`, `--card`) unclamped. Refused for a card of integer samples, which is always clamped to its full scale, and refused without `--play`, `--device` or `--card`. By default every card output is clamped to full scale, and samples that are not numbers are made silence; the status line says `N samples clamped, M non-finite` when either happened. |

## `anyway record <DIR> [STREAM]...`

Records several streams at once, each channel to a file of its own, all
beginning at the same sample: [recording.md](recording.md). A `STREAM` is a
part of an announced name, an SDP file (all its streams), an address a stream
is sent to (`239.1.2.3` or `239.1.2.3:5004`), or an `rtsp://` address. PTP runs
as for `receive`, on the domain most of the streams name.

| Flag | Default | Meaning |
|---|---|---|
| `--all` | off | Record every stream that is announced. One sent to another computer only is left out, and said. |
| `--look <SECONDS>` | 35 | How long to look for the streams. With `--all` the recording begins after that; else as soon as all are found, and one that is not found is an error. |
| `--file-per-stream` | off | One file for each stream, with all its channels. |
| `--seconds <N>` | until Ctrl-C | The length of the recording. |
| `--stream-clock` | off | Ignore PTP: line every stream up by when its packets come. |
| `--secondary-interface <ADDR>`, `--primary-only`, `--redundancy-class <a\|b\|d>`, `--rtcp <on\|off>` | as for `receive` | For streams sent twice, and unicast ones. |

The files are 24-bit PCM, and 32-bit float for an F32 stream, whose every value is
kept, also one above full scale or that is no number.

## `anyway send`

Sends a stream, announced over SAP when its destination is multicast: a test tone by default,
or a sound card input, or what programs play to a PipeWire card.

| Flag | Default | Meaning |
|---|---|---|
| `--name <NAME>` | `Anyway tone` | Announced stream name. |
| `--dest <ADDR>` | `239.69.x.y`, from this machine's address | Multicast group, or a unicast address (ST 2110-10 clause 6.5). A stream to a unicast address is not announced over SAP: use `--sdp-out` to give the receiver its description. A public address is warned about: the stream is neither encrypted nor repaired on the way ([linking-sites.md](linking-sites.md)). |
| `--port <N>` | 5004 | UDP port. |
| `--ttl <HOPS>` | 32 to a multicast group; the system's own (usually 64) to a unicast address | How many routers the packets may pass, 1 to 255 (1: none). A multicast stream's is stated in its description. |
| `--channels <N>` | 2 | Number of channels: 1 to 8 for the default 48 kHz L24 1 ms packets. More are allowed only in packets shorter than 1 ms (`--packet-time` 125, 250 or 333), up to the payload limit (`crates/anyway-stream/src/send_session.rs:84-93`). |
| `--rate <HZ>` | 48000 | One of 44100, 48000, 88200, 96000, 176400, 192000, for a tone, `--input` and `--card` alike. Rates other than 48000 are tested on loopback only, not against hardware. |
| `--encoding <L16\|L24\|L20\|AM824\|F32>` | L24 | Sample encoding, in either case. L20 is RFC 3190, not AES67: AES67 and ST 2110-30 receivers may refuse it. AM824 is SMPTE ST 2110-31 (AES3): whole AES3 signals (an even `--channels`), at 44.1, 48 or 96 kHz, in 1 ms or 125 µs packets ([formats.md](formats.md)). F32 is Anyway Stream's 32-bit float (`x.anyway-F32`), Anyway Stream to Anyway Stream only, not AES67: other makers' gear will refuse it. F32 fits 7 channels at 48 kHz in 1 ms packets. |
| `--payload-type <PT>` | 97 for L16 and L24, 120 for L20, 121 for AM824, 122 for F32 | RTP payload type, 96 to 127. A receiver set up by hand rather than from the description matches packets by payload type alone (AES67 8.4): giving an L20 or F32 stream another type, 97 above all, takes away what keeps such a receiver from reading it as L24 or L16. |
| `--packet-time <US>` | 1000 | Packet time in microseconds: 125, 250, 333, 1000 or 4000. |
| `--tone <HZ>` | 1000 | Tone frequency. |
| `--level <DBFS>` | -20 | Tone level in dBFS. |
| `--free-run` | off | Send without a PTP leader, timed by this machine's clock. |
| `--input` | off | Send the default sound card input instead of a tone. Opened at `--rate` when the input offers it, else at its own rate and resampled; it says which at start. Only an ALSA `hw:` input is said to convert nothing; for any other (a PipeWire or PulseAudio plug-in) it says a sound server may convert. Even at the same rate the card's drift is steered out, so the samples are not the card's own bit for bit. |
| `--input-device <ID\|NAME>` | none | Send this input: an id, or part of a name that fits one device. |
| `--capture-delay-ms <MS>` | 25 | How long after capture a sample is sent. Must cover the sound card's block size and the resampler's look-ahead of 48 card frames (1.09 ms at 44.1 kHz, 1.00 ms at 48 kHz; 32 frames, 0.33 to 0.36 ms less, up to 0.1.0-beta.2). A card at about 1.84 times the stream's rate or more is halved first and read further ahead: for a 44.1 or 48 kHz stream, 1.47 to 1.57 ms from a 96, 192, 384 or 768 kHz card, 2.01 to 2.12 ms from 88.2, 176.4, 352.8 or 705.6 kHz. On Linux a card that overruns three times within 10 s is opened again at longer blocks, as far as this delay covers; a line says when it did, or that the delay has to be raised. |
| `--card [NAME]` | off; `Anyway` if given with no name | Send what programs play to a PipeWire sound card clocked by the network. Linux, in builds with the `pipewire` feature. The card asks PipeWire's graph for `--rate`; when the graph runs at another rate (it moves only to a rate in `default.clock.allowed-rates`, with nothing else playing) PipeWire resamples, and the status line ends "resampled by PipeWire" rather than "native rate", with what would make it native said once. |
| `--card-cycle-ms <MS>` | 5 | With `--card`, the length of each cycle, which is also the delay added: the whole number of packets nearest it. 1 to 20. 1 leaves a program no room to wake late. |
| `--secondary-interface <ADDR>` | none | Send every packet a second time, on a second leg from this interface address (SMPTE ST 2022-7), announced as one duplicated stream. PTP runs on `--interface` only. Tested on loopback, Anyway Stream to Anyway Stream only. |
| `--secondary-dest <GROUP>` | `239.69.x.y` from the second leg's address | The second leg's destination: a multicast group, or a unicast address when `--dest` is one too (one leg multicast and the other unicast is refused). Without `--secondary-interface` the second leg is sent from `--interface` and needs a destination of its own: another port is not enough (ST 2110-10 clause 8.5). |
| `--secondary-port <N>` | the value of `--port` | The second leg's UDP port. |
| `--keep-alive <stop\|watch\|off>` | stop | With a unicast `--dest`: what is done when the receiver is gone: see "Is the receiver still there?" below. `watch` only says it, and never stops; `off` asks the receiver nothing. |
| `--rtcp <on\|off\|all>` | on | With a unicast `--dest`: send short RTCP reports to the port after `--port`, about every 5 s. An Anyway Stream receiver answers them. `off` for a receiver that uses that port for another stream. `all`: to a multicast group too, sender reports only (AES67-2023 clause 6.3). Use it only for a receiver that needs them: see [how it works](how-it-works.md#reports-to-a-multicast-group). |
| `--sdp-out <FILE>` | none | Write the stream's SDP description to this file, or to standard output for `-`, when the stream starts and again at each new version (a new grandmaster, or its time becoming or ceasing to be traceable). A file is replaced whole (written beside it, then renamed over it). With `-`, standard output carries the description only and the status lines go to standard error. |
| `--channel-order <ORDER>` | none | Declare how the channels group, in an `a=fmtp` line (SMPTE ST 2110-30 clause 6.2.2, the `SMPTE2110` convention): Table 1's symbols separated by commas, first channel first, covering every channel (`M`, `DM`, `ST`, `LtRt`, `51`, `71`, `222`, `SGRP`, or `U01` to `U64` for channels of no defined group; and `AES3`, an AES3 signal of any kind in two channels, with AM824 only: SMPTE ST 2110-31 clause 6.2). For example `ST`, or `51,ST` for 8 channels. Without it, receivers take every channel as undefined. |
| `--timestamp-mode` | off | Say in an `a=fmtp` line that the timestamps are made anew when sent (`TSMODE=NEW`) and the transmission delay in µs (`TSDELAY`): the packet time, and with `--input` the `--capture-delay-ms` too, as a captured packet is stamped with its capture instant (SMPTE ST 2110-10 clauses 7.8, 8.7). Refused with `--card`, where the delay from a program's playing is not known. Without it, receivers presume `NEW`. |
| `--name-grandmaster` | off | Name the PTP grandmaster only. Without it, a stream timed by a grandmaster whose time is traceable (PTP timescale, timeTraceable, clockAccuracy 250 ns or better) is described by the grandmaster and domain and then, on a second `a=ts-refclk` line, as `ptp=IEEE1588-2008:traceable`, as ST 2110-10 clause 8.2 requires. For receivers that take only one `ts-refclk` line. |
| `--serve-sdp` | off | Serve the stream's description and list it the RAVENNA way: see "Serving a stream's description" below. |
| `--sdp-port <N>` | 8554 | With `--serve-sdp`, the TCP port for HTTP and RTSP alike. 554, RTSP's own, needs the privilege to bind it. |
| `--sdp-allow <PREFIX>` | none | With `--serve-sdp`, let this address or prefix connect too (such as `203.0.113.0/24`; /8 or longer), besides loopback and the interface's subnet. Repeatable. |
| `--seconds <N>` | until Ctrl-C | Stop after this many seconds of real time. |

Without a PTP leader, `send` by default listens 6 s, then (on a wired link)
serves, as the best clock heard, and carries on. It waits up to 15 s for a
time and stops with an error that names `--grandmaster` and `--free-run` only
when it cannot serve: with `--no-serve`, `--ptp-profile st2059-2`, or on a
wifi or unknown link.

### Is the receiver still there? (unicast `--dest`)

A stream sent to one device is no use when that device is gone, and it can
flood the network. So `send` watches the receiver, as AES67-2023 clause 6.3
asks, and stops the stream within 60 s when it can tell that the receiver is
gone (its machine is, or says that the port is closed). It asks for
it every 2 s from then on (a report and a ping) and goes on by itself when it
is heard. Each change is said in one line.

| What is heard | What `send` does |
|---|---|
| The receiver reports (`anyway receive`, or any receiver with RTCP) | Sends |
| No reports, but its machine answers pings (most other makers' devices) | Sends |
| The receiver says goodbye, or its reports end | Sends on if its machine is there and has not just refused the port: another receiver may have it. If the port is refused in the minute after, it stops |
| Its machine says that nothing receives on the port | Stops after 30 s of it, unless reports come. A machine says so about once a second for all its ports together, so many streams whose receivers all end at once take longer: the last of 8 some 75 s, of 16 up to 90 s, of 32 about 2½ minutes, of 64 about 4 (measured for 16, 32 and 64 streams of one program on Linux). Streams split over several programs take longer, as each program knows only its own: 64 in two programs some 7 minutes, in four or more over 20 (simulated) |
| Nothing any more, neither reports nor pings | Stops 45 s after the last answer. On the own network (Linux) a machine that still answers ARP counts as there |
| Nobody on the own network has the address (Linux) | Stops after 7 s of it: nothing arrives there anyway |
| Nothing at all, from the start | **Sends on**, with the warning "Nothing heard from the receiver": a firewall looks the same as a missing device. With `--conformance aes67=strict` it stops after 55 s |

**What is never stopped.** A machine that is there but never says that a port
is closed (many firewalls, Windows' among them) is sent to on and on after its receiver
has ended, also with `--conformance aes67=strict`.

**A closed port behind a cable that comes and goes.** If the machine answers no pings,
only the ARP table shows it, and that is late to forget it. So each time the machine
goes away the stream may be sent to it for some seconds by mistake: with a cable out
and in every 20 to 60 s, about a tenth to a sixth of the stream in all.

**Going on.** A receiver that reports has the stream back in about 2 s. One that
does not has it as soon as its machine answers, if only the machine was
missing (a cable, a switch). If its port was refused, `send` looks whether it is open: silent
packets for 3.5 s while its machine answers, and it goes on if none is
refused. That takes some 5 to 15 s; many streams to one machine take turns, about
5 s each. After a wrong guess it waits longer each time, up to a minute, and says
"looks again in N s". (In a pair whose other path plays, the packets of a look
carry the programme, as both paths have to be equal.)

**What stays stopped** until it is heard, though it may be there: behind a router,
a receiver whose machine answers no pings and that sends no reports, once its port
was refused or a firewall drops everything. On macOS and Windows the same on the own network, after a
refusal. `--keep-alive watch` sends all the same.

Pings need no privilege. Where Linux forbids them (`net.ipv4.ping_group_range`),
`send` says so. Tried on Linux, and on one real Windows 11 machine within the machine
itself (a closed port stops the stream there after 30 s); on macOS the parts other
than reports are written from the system's documentation.

On Windows `anyway receive` holds the port after a unicast stream's for its reports
as long as it runs: another program cannot open that port meanwhile. On Linux it can. `--rtcp off`
leaves the port alone.

The receiver's firewall has to let in the port after the stream's (5005 for
5004) for reports. Without it the sender goes by pings.

### Serving a stream's description (`--serve-sdp`)

`anyway send --serve-sdp` serves the stream's description (SDP) to whoever
asks, as SMPTE ST 2110-10 clause 8.1 wants it obtainable, and lists the
stream the RAVENNA way, so that RAVENNA browsers (and `anyway discover`)
find it without SAP:

```
target/release/anyway --interface 192.0.2.10 send --serve-sdp
curl http://192.0.2.10:8554/sdp/<session id>.sdp      # both paths are printed at start
curl http://192.0.2.10:8554/by-name/Anyway%20tone
target/release/anyway receive --rtsp rtsp://192.0.2.10:8554/by-name/Anyway%20tone
```

- One TCP port (`--sdp-port`) answers HTTP `GET` and `HEAD` and RTSP
  `DESCRIBE` and `OPTIONS` of `/sdp/<session id>.sdp` and
  `/by-name/<name>`, on the `--interface` address only, never `0.0.0.0`.
  The answer is `application/sdp` with `Cache-Control: no-cache`: the
  same text SAP announces, each new version (a new grandmaster, traceable
  time) as it is made.
- The listing is an `_rtsp._tcp` service of subtype `_ravenna_session`,
  named as the stream, over multicast DNS on that interface. A name
  another device holds is renamed (`Anyway tone (2)`), said, and served
  under both names.
- Only loopback, the interface's own subnet and the prefixes given with
  `--sdp-allow` may connect; others are dropped and said. At most 8
  connections at once and 4 from one address, a request head of 4 KiB,
  5 s a connection. HTTP requests must name an IP address, `localhost` or
  a `.local` name as their `Host` (against DNS rebinding: a `.local` name
  is one a host on the same link claims), and no CORS header is sent.
  Refusals, connections cut off at the time limit and a description too
  long to serve are said once a second, off the sending thread. There is
  no TLS and no authentication, and nothing can be changed through it.
- Tested on loopback only: the tests use plain sockets and Anyway
  Stream's own RAVENNA browser and client, and `curl` was tried by hand.
  No RAVENNA controller (ANEMAN, Merging) has been tried; whether one
  takes a port other than 554 from the listing, or wants TXT data in it
  (none is sent), is not known.

The library part is `anyway_stream::describe_server`: a catalogue of
descriptions that a sending thread updates without waiting, the server,
and the listing. NMOS IS-05's transport file will be served from the same
catalogue.

## `anyway link`

Carries audio between two sites over a private network or a VPN: one end
listens, the other calls, and audio goes either way or both over one UDP
port. Lost packets are asked for again, and the delay is measured and then
held. Not encrypted yet, so public addresses are refused. No PTP,
announcements or control cross it. How to use it, and what to do when it
does not work: [linking-sites.md](linking-sites.md).

| Command | Meaning |
|---|---|
| `anyway link listen --from <ADDR>` | Waits for a call. `--from` names the other end's private or VPN address (repeatable, at most 16); nobody else is answered. |
| `anyway link call <ADDR[:PORT]>` | Calls an end that listens (port 5010 unless given; `[ADDR]:PORT` for IPv6). Nothing has to be opened on this side. |
| `anyway link status` | Shows this user's running links on this machine: what each is doing, its last hour, and lines that begin with `!` for what is wrong and what to do. Exit status 0 when all are well, 3 when one is not, 1 when none runs. |

The first two take:

| Flag | Default | Meaning |
|---|---|---|
| `--bind <ADDR[:PORT]>` | the address the system reaches the other end from; port 5010 to listen, any to call | This machine's address the link uses: private or a VPN's, never all addresses. |
| `--name <NAME>` | `Anyway` | This end's name, shown at the other. |
| `--tone [HZ]` | off; 1000 if given with no number | Send a test tone. |
| `--level <DBFS>` | -20 | The tone's level. |
| `--input`, `--input-device <ID\|NAME>`, `--capture-delay-ms <MS>` | off | Send a sound card input, as for `send`. With no tone and no input this end only receives. |
| `--channels <N>` | 2 | Channels sent, 1 to 8 (8 needs 48 kHz or less in 1 ms packets). |
| `--rate <HZ>` | 48000 | Sample rate sent. |
| `--encoding <L24\|L16>` | L24 | Encoding sent. |
| `--packet-time <US>` | 1000 | 1000 or 4000. 4000 needs less of the line, and fits two channels of L24 at 48 kHz. |
| `--play`, `--device <ID\|NAME>` | off | Play what the other end sends, on the default or this output. |
| `--wav <FILE>` | none | Record what the other end sends, as 24-bit PCM, silence where audio was missing. |
| `--delay <short\|normal\|safe\|MS>` | normal | The delay its audio is played at: chosen from the line, measured for 10 s, and then held; or a fixed 20 to 2000 ms. |
| `--max-channels <N>` | 8 | The most channels taken from the other end; a call that offers more is refused. |
| `--max-rate <HZ>` | 48000 | The highest sample rate all those channels may have; fewer may have more (8 at 48000 allow 4 at 96000). With `--max-channels` this settles the memory taken for them: 8 MiB as it is. |
| `--ptp` | off | Time the audio sent by the PTP clock on `--interface` (`--domain`, default 0). This machine follows and never serves. With traceable grandmasters at both ends, audio plays at its timestamp plus a fixed delay. |
| `--seconds <N>` | until Ctrl-C | Stop after this many seconds of real time. |

The other PTP flags have no effect on `link`.

## `anyway card`

macOS only: puts streams on the Mac sound card's inputs and sends its
outputs, with the card on the network's clock. It needs the sound card's
plug-in, which `cargo install` does not provide
([macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md)).
On other systems it stops with an error.

Its PTP clock serves as the other commands' does: whenever it is the best
clock on the network, at priority1 250 (behind any clock announcing 249
or less; simulated) with its true quality, on
a wired link only; `--no-serve` to only follow, `--grandmaster` to serve
at `--priority1`. It writes PTP 2.1 (IEEE 1588-2019) as the other commands
do; `--ptp-minor-version 0` writes 2.0 (up to 0.1.0-beta.4 it wrote 2.0
always and refused `--ptp-minor-version 1`).
Its identity, when it may serve, is the network card's, the same on each
run (Windows included since 0.1.0-beta.5; before, it was read only on
Linux and macOS). A second program on the same machine and card (an
Anyway Route engine, another `anyway`) finds the first's identity held
and takes the next lasting one made from the same card, so they never
share one; `--clock-id` overrides. A clock that only follows, or has no
card address to use, takes one made up for the run.

| Flag | Default | Meaning |
|---|---|---|
| `--file <FILE>` | none | A mapping file (TOML) of the streams and the card's size. |
| `--receive <NAME@CHANNELS>` | none | Receive a stream onto input channels, such as `NAME@1-8`. Repeatable. |
| `--send <NAME@CHANNELS>` | none | Send output channels as a stream, such as `NAME@1-2`. Repeatable. |
| `--inputs <N>` | the card as it is, grown to fit | The card's input channels. |
| `--outputs <N>` | the card as it is, grown to fit | The card's output channels. |
| `--free-run` | off | Do not wait for a PTP leader: sends are timed by this Mac's clock until PTP locks, then moved to PTP and announced again. |
| `--stream-clock` | off | Time received streams from their own packets and ignore PTP. For Wi-Fi and receive-only use: with any `--send`, every receive stays silent. |
| `--hold-delay` | off | With `--stream-clock`, follow changes in the network's delay ten times more slowly. |
| `--link-offset-ms <MS>` | 10, or 250 when timed from the stream's packets | Delay from a received sample's timestamp to the card's input. At least 6: less is raised to 6, and said so. |
| `--seconds <N>` | until Ctrl-C | Stop after this long. |
| `--card-headroom` | off | Let samples beyond full scale through to the card's inputs unclamped. By default they are clamped to full scale, samples that are not numbers are made silence, and the status line says `N samples clamped, M non-finite` when either happened. |
| `--rate-mismatch <keep\|match>` | `keep`, or the mapping file's `rate_mismatch` | What the card does about a stream at another rate than its own. `keep`: the card keeps its rate. On the bridge a stream at another rate is silent, with both rates. On the PipeWire cards PipeWire converts as today. `match`: the first stream the card's clock can carry chooses the card's rate, once a run: the card is moved to it if no send is running (added and not removed) and the card offers the rate; otherwise that stream, and any later one at another rate, is silent and says why it `could not be matched`. The Mac's card runs at 48000 Hz only, so under `match` a stream at 44100 Hz says `could not be matched: the card does not offer 44100 Hz`, and the card's real-time thread is not stopped to ask it. In a mapping file: `rate_mismatch = "keep"` or `"match"`, for the whole card only; the flag replaces the file's. |
| `--force-shared-rate` | off | For the PipeWire cards only. Refused here: `--force-shared-rate: there is no shared graph on this card`. |

## `anyway doctor`

New in 0.1.0-beta.4. Checks
this computer and the network it is on for the usual audio-over-IP
problems, and prints one line per check: `OK`, `WARN`, `FAIL`, or `SKIP`
(not checked or not judged, with why), each with the lines it saw and a
one-line fix. Paste its output into a report: it answers most of what we
would ask first.

It reads only, and every check is bounded: the whole run takes the
listen (5 s by default), or longer only if the system's own tools are
slower to answer, and each of those is cut off (after 3 s; PowerShell on
Windows after 8 s). What it sends: a join of the test group
239.255.65.68 and one small packet a second to it (UDP port 50867, time
to live 1, so no router passes it on); joins of the PTP group
224.0.1.129, the SAP group 239.255.255.255 and the multicast DNS group
224.0.0.251, to listen; and multicast DNS queries for RAVENNA sessions
and a description from each device that lists one, as `discover` does.
It sends no PTP (no Delay_Req either, so no path delay is measured), and
changes no setting: no firewall rule, no interface setting, no clock. The
one exception is `--stamp-test`, below.
The test packets go to the switch like any multicast; two machines
running `doctor` at the same time hear each other's, which shows
multicast crossing the network between them. On Windows, the first run
of a new build may bring up the firewall's question whether to let it
receive; and as on Windows the PTP sockets are opened shared
(`SO_REUSEADDR`), a PTP datagram sent to this machine alone may reach
`doctor` instead of another PTP program during the listen.

| Flag | Default | Meaning |
|---|---|---|
| `--seconds <N>` | 5 | How long to listen, 1 to 600 s of real time. Conflicts with `--long`. |
| `--long` | off | Listen 130 s: an IGMP querier asks every 125 s by default, and devices repeat SAP announcements about every 30 s, so a short run often misses both. |
| `--json` | off | Print the report as one JSON object on standard output instead of text (the notice of what is sent still goes to standard error). |
| `--stamp-test` | off | After the listen, also test the card's stamps of what it sends: see "The stamp test" below. Linux, on a card with a PTP clock. Needs `cap_net_admin`, the right to ports 319 and 320, and read access to `/dev/ptpN`. |

It reads `--interface`, `--domain` (the domain whose leader it judges;
it hears every domain), and `--dns-domain` and `--dns-server` (where to
look for sessions). Other global flags mean nothing to it.

The checks, always all of them, in this order:

| Check | What it looks at | OK, WARN, FAIL |
|---|---|---|
| `interface` | whether the interface is wired or Wi-Fi | WARN on Wi-Fi, or a link not known to be either (VPN, virtual device, tether) |
| `link` | speed, duplex, MTU | on a wired link: FAIL under 100 Mb/s or at half duplex, WARN with an MTU under 1500. On any other link SKIP, with what was read |
| `eee` | Energy-Efficient Ethernet on this port | WARN when on (and, on Linux, in use); its sleep and wake add varying delay |
| `multicast` | the test group: joined, and its packets heard coming back; other machines running `doctor` heard | FAIL when the join is refused or nothing comes back. OK alone shows this machine's own multicast works, not the switch: it says so unless another machine was heard |
| `igmp` | IGMP queries arriving on this interface (the socket is tied to it), with the querier's address and version | WARN when none is heard; on a run shorter than 125 s it says to use `--long` |
| `ptp` | every PTP clock heard, on every domain; which leads on `--domain` by the best timeTransmitter clock comparison; the version each writes (2.0 or 2.1); followers heard | WARN when no leader is heard, or when two clocks keep announcing as grandmaster; FAIL when leaders are only on another domain (and it names the `--domain` to pass) |
| `ptp-identity` | one port identity (clock identity and port number) sent from more than one address | FAIL: two machines share an identity (a cloned image, or one `--clock-id`). One clock whose ports send from several addresses is fine, and said |
| `dscp` | the DSCP the leader's Syncs arrive with; and, from another machine running `doctor`, whether its marked test packets keep their mark | OK when the leader's Syncs are marked (46, EF, as AES67 asks, or another mark, which is said), or a peer's 34 arrives as 34; WARN when they arrive unmarked (0) or a peer's mark is changed. From the leader alone it cannot tell a device that does not mark from a switch that clears marks, and says so |
| `stamps` | whether the network card stamps PTP packets going out and coming in, and has a clock of its own; whether its filter takes PTP 2.0 and 2.1; whether its setting is on, and whether a PTP program runs on it; a right this program lacks, with the command that gives it; the driver and kernel. With `--stamp-test`, how late the slowest send stamp came and how many did not | OK when the card can, and when it cannot (Anyway then stamps in software); a missing right is said with its fix, not graded. WARN when another program holds the card's setting in a way Anyway cannot use, when PTP arrives and the card passes it over (8 or more of a version, none stamped), when send stamps come late or some do not, when a stamp test asked for was not made, or when it could not leave the card as it was; FAIL when no send stamp came. SKIP on Wi-Fi, on a virtual card, on a bond of several cards, and where the system does not say (macOS, Windows) |
| `time` | whether this machine's clock is kept by a time service; on Linux, which time programs run (chronyd, ptp4l, phc2sys, ...); the leader's time against this machine's clock, its UTC offset and timescale flags | OK, with the fix as a note, when no time service keeps the clock (audio does not need one); SKIP when it cannot be told (macOS, or a clock kept by phc2sys); WARN when the leader states a UTC offset other than 37 s as valid, or when both say they keep true time on the PTP timescale and are more than a second apart |
| `sessions` | the streams announced over SAP or listed by RAVENNA devices, and problems in their descriptions: two senders on one multicast address and port (FAIL), one name from two senders, no reference clock, a reference clock that is not the domain's leader or is on a domain with no leader, an encoding outside AES67 (L20, F32), a stream left out (protected, or an encoding this build cannot read). One device announcing a stream over SAP and listing it for RAVENNA, or again after a restart, is one sender. Settings only some AES67 devices take (not 48 kHz, not 1 ms packets, more than 8 channels) are listed as notes, not graded | SKIP when none is heard on a run under 35 s; OK, saying so, when none is heard in 35 s or more |
| `ports` | UDP 319, 320, 5004, 9875 and 5353: free, shared with another program, or held by one that does not share | FAIL when held: on 319 or 320 that is another PTP program (ptp4l or a vendor's service), which matters if Anyway is to take part in PTP on this machine |
| `firewall` | the firewall's settings, as far as they can be read without root | see the table below |
| `permissions` | Linux only: whether this program may use ports 319 and 320 (`cap_net_bind_service`, or `net.ipv4.ip_unprivileged_port_start` at 319 or less) | FAIL without; the fix is the `setcap` line with this program's path. SKIP when run as root, which has every permission, with the `setcap` line; SKIP on other systems, which need none |
| `realtime` | a short-lived thread asks for real-time scheduling as the sending thread does | WARN when refused |

What is not available where:

| Check | Linux | macOS | Windows |
|---|---|---|---|
| `interface` | sysfs | system's list of ports | PowerShell, the adapter's media type |
| `link` | sysfs | `ifconfig` | PowerShell (`Get-NetAdapter`, `Get-NetIPInterface`) |
| `eee` | `ethtool --show-eee`, wired ports only; SKIP without `ethtool` | the `energy-efficient-ethernet` media option, wired ports only | the adapter's advanced property, where its driver shows one |
| `igmp` | needs root or `CAP_NET_RAW`; SKIP without | needs root; SKIP without | not built: SKIP |
| `dscp` | yes | yes | SKIP: the received DSCP is not read on Windows |
| `stamps` | what `ethtool -T` and `ethtool -i` ask the kernel, `/dev/ptpN`, `/proc/net` | SKIP: the system does not say | SKIP: not asked |
| `time` | the kernel's clock state (glibc builds) | SKIP: whether macOS's time service shows in the kernel's state is not verified | `w32tm /query /status` |
| `firewall` | firewalld only (`firewall-cmd`): the interface's zone, its ports, services (`ptp`, `mdns`), protocols (`igmp`) and simple rich rules; SKIP, not judged, when the zone has rich rules it does not read (with a source, a limit, and the like), and for other firewalls, which need root to read | the application firewall (`socketfilterfw`): off, on, or blocking all | the profile for this network's category and the inbound rules for this program (read, never changed; rules of a domain's policy may be missed): OK when it is off or a rule lets this program receive; FAIL when no rule does, when a rule blocks it, or when everything is blocked; WARN when the rules leave out audio or announcements. The fix is the exact `New-NetFirewallRule` command. Shut, the check is printed first, and `ptp` points to it |
| `permissions` | yes | SKIP: not needed | SKIP: not needed |

**Which PTP versions a card takes.** Linux's filters name "PTP version 2" and
do not tell 2.0 from 2.1; some cards then stamp 2.0 and pass over 2.1. So
`stamps` says "the driver does not say" for 2.1, unless the filter stamps
every packet, or PTP of that version was heard while the card was set to
stamp. `doctor` looks at that during the listen when the card is set already
(by a PTP program, or `hwstamp_ctl`), and during the stamp test.

**The stamp test** (`doctor --stamp-test`). It sends 160 PTP Delay_Reqs in
10 s, half PTP 2.0 and half 2.1, to 224.0.1.129 port 319 with a time to live
of 1, and times the card's stamps of them. Nobody follows whoever sends a
Delay_Req, and nobody answers one on a domain without a leader. The domain is
the first from 100 to 126, then 64 to 99, that was not heard in 5 s or more
(`--seconds` under 5 is taken as 5), is not `--domain`, and is not named by a
stream heard. A stamp later than 20 ms is late (a clock here waits no longer),
and one not there after 1 s did not come. How late is measured in this
program, as the clock sees it: on a busy machine that includes the wait for
the processor.

Before it sends, it says on standard error what it will send, how the card's
setting changes, and the command that puts it back should the program be
killed. Afterwards it puts the setting back itself, also when stopped with
Ctrl-C. Only if something else changed the setting meanwhile, or a PTP program
started that may be using it, is it left as it is, with a WARN and the
command. On some cards a new setting drops the link
for a moment.

It is not made, and says why with a WARN (so exit status 3 at least):

- while a PTP program runs on the card, or may: one on PTP's port, a process
  such as `ptp4l` whatever card it uses, or a socket that hears every
  protocol, as `ptp4l -2` opens (and `tcpdump` too);
- while the card's setting is on, whoever set it (chronyd's `hwtimestamp`, or
  a program that has ended);
- on a bond or team, without a link, without the rights it needs, while
  another stamp test runs, or when PTP could not be heard, so that no domain
  is known to be free.

It looks once a second whether a PTP program has started, and then stops,
leaving the card on for that program. Another `doctor` that only listens does not matter.

Not checked anywhere: two machines with the same host name, a switch's
own settings (snooping, QoS profile), and anything that would need a
packet capture.

Exit status: 0 when nothing is WARN or FAIL (SKIP does not count), 3
with at least one WARN and no FAIL, 4 with at least one FAIL; 1 when the
run could not start (no interface), 2 for refused arguments. A run as
root says so in its head line (`, run as root`).

The JSON object, for scripts:

    {"schema_version":1,"tool":"anyway doctor","version":"...","os":"linux",
     "root":false,"interface":{"name":"eth0","address":"192.0.2.10"},
     "domain":0,"seconds":5,"exit_status":3,
     "checks":[{"id":"interface","status":"ok","summary":"eth0: wired",
                "fix":null,"details":[]}, ...],
     "counts":{"ok":9,"warn":1,"fail":0,"skip":4}}

`schema_version` is raised only if a field is renamed or removed; fields
and check ids are only added. `checks` holds every id of the table above,
once each, in that order: a check that is not made on this system, or
whose part of the run did not come back, is there as `skip`. `status` is
`ok`, `warn`, `fail` or `skip`; `fix` is a string or `null`; `details` is
a list of lines. The check `stamps` has a `data` object besides, on Linux:
`driver`, `kernel`, `stamps_sent`, `stamps_received`, `clock` (`"/dev/ptp0"`
or `null`), `setting` (`tx_type` and `rx_filter`, Linux's numbers, or an
`error` number), `ptp_program` (`none`, `card-unknown`, `on-this-card`),
`missing_rights`, `ptp_2_0` and `ptp_2_1` (`filter`: `yes`, `no`,
`not-stated` or `null`; `arrivals`: `heard` and `stamped`), and `stamp_test`:
`null` when not asked for, or `made`; with it `why` when not made, else `domain`,
`ptp_2_0` and `ptp_2_1` (each `sent`, `came`, `late`, `missing`,
`slowest_us`); and always `setting_after` (`untouched`, `put-back`,
`left-to-another`, `left-on`, `failed`). `seconds` is the time actually listened (shorter after
Ctrl-C). `exit_status` is the process's exit status. The ids are fixed;
the wording of the lines is not.

The output holds addresses, clock identities and stream names: see
"What not to paste" in [HELP-WANTED.md](HELP-WANTED.md) before posting it.

## Exit codes

From `main` in `tools/anyway-cli/src/main.rs`, and from running the
program with bad arguments (`doctor` adds 3 and 4, `link status` and `ptp status` 3, above, and `record` 3 when something is missing):

| Code | When |
|---|---|
| 0 | The command finished: it ran to `--seconds`, or was stopped with Ctrl-C (SIGINT), SIGTERM or SIGHUP (on Windows Ctrl-C or Ctrl-Break), or was a listing (`interfaces`, `devices`, `discover`), or was `--help` or `--version`. |
| 1 | Any error. The command prints `error: <reason>` on standard error. |
| 2 | The arguments were refused before anything ran: an unknown flag, a missing value, a value out of range, two flags that conflict. Printed by the argument parser (clap), which uses 2. |

Errors that give exit 1 include: no interface with an IPv4 address; no
clock answering `ptp query`; a bad
`--clock-id` or `--dns-server`; `--dns-server` without `--dns-domain`;
`--ptp-profile st2059-2` with `card`; `--grandmaster` or a domain over 127 with `--ptp-profile st2059-2`; `receive` with no
stream, `--sdp` or `--rtsp`; a description with no audio stream this build
can read (L16, L24, L20 or F32), or a protected one; a name that fits several streams; a stream `record` was asked for and did not find; no PTP leader
within 15 s on `send` that cannot serve (`--no-serve`, `st2059-2`, wifi or
unknown link; see the table); every packet failing to send; a
receive that ends because its stream stopped ("stopped receiving: ...");
and `card` on a system other than macOS.

There is no separate code for "a stream had losses": in the code read,
`receive` reports lost and late packets in its output and returns an
error only for the reasons above.

SIGINT, SIGTERM and SIGHUP (on Windows Ctrl-C and Ctrl-Break) all stop a
command the same way, with the final summary and status 0. On Windows,
closing the console is the same request, but Windows ends the process a
few seconds after it, so it is best effort and not tested.

## Examples

All use documentation addresses (192.0.2.x, 198.51.100.x, 239.255.x); replace
them with your own. `interfaces` and `devices` touch no network. `ptp`,
`receive` and `send` follow PTP and send Delay_Req, and `send` puts a stream
on the network: run them on a test network first.

```sh
# The interfaces, the sound card, and what is announced for 10 s
anyway interfaces
anyway devices
anyway discover --interface 192.0.2.10 --seconds 10

# Check this machine and the network, for 5 s, then for 130 s with root
# (to hear an IGMP querier); exit status 0, 3 (warnings) or 4 (failures)
anyway doctor --interface 192.0.2.10
sudo anyway doctor --interface 192.0.2.10 --long --json > doctor.json

# Also whether the network card's stamps of sent PTP come, and how late
# (Linux; sends PTP on a domain nobody uses)
sudo anyway doctor --interface 192.0.2.10 --stamp-test

# Follow PTP for a minute and never serve time
anyway ptp --interface 192.0.2.10 --no-serve --seconds 60

# Receive a stream by part of its name and record it to a WAV file
anyway receive --interface 192.0.2.10 --no-serve "Mixer" --wav out.wav

# Receive from a description file, with no discovery
anyway receive --interface 192.0.2.10 --sdp stream.sdp --play

# Find streams through a DNS server instead of multicast
anyway discover --interface 192.0.2.10 \
    --dns-domain audio.example.com --dns-server 198.51.100.53

# Send a tone to a unicast address, write its description for the receiver
# (`--no-serve`: follows PTP, and without a leader stops after 15 s)
anyway send --interface 192.0.2.10 --no-serve --dest 198.51.100.20 \
    --sdp-out tone.sdp --seconds 30

# Send a tone with no PTP at all, to a multicast group
anyway send --interface 192.0.2.10 --free-run --dest 239.255.1.1 --seconds 30
```
