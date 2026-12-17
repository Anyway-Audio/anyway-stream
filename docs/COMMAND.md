<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this
file, You can obtain one at https://mozilla.org/MPL/2.0/.
-->

# The `paradiso` command

A reference for every subcommand, flag, default and exit code of the
`paradiso` command (crate `paradiso-cli`), version 0.1.0-beta.1.

**The flags are not frozen during beta.** By the owner's ruling of
2026-12-16 they may change in any beta, each time with a note in the
[CHANGELOG](../CHANGELOG.md), and they freeze at 1.0
([stability.md](stability.md)). The text the command prints is not frozen
at any stage.

This page was written from the program's argument definitions
(`tools/paradiso-cli/src/main.rs`) and its `--help`. Nothing in CI checks
that the two agree. If they differ, `paradiso --help` is right.

Usage: `paradiso [OPTIONS] <COMMAND>`. The options of the next section may
come before or after the subcommand.

## Options for every subcommand

| Flag | Default | Meaning |
|---|---|---|
| `--interface <ADDR>` | the first interface with an IPv4 address; the command says which | IPv4 address of the interface to use. `paradiso interfaces` lists them. |
| `--domain <N>` | 0 | PTP domain (0 to 255). |
| `--grandmaster` | off | Serve as PTP grandmaster at `--priority1` when no better clock is on the network, on a wired link only. Without it, the command still serves when it hears no master at all, as a clock of last resort (priority 255), on a wired link only. Conflicts with `--no-serve`. |
| `--no-serve` | off | Follow PTP only; never serve time, even when no master is heard. For `ptp`, `receive` and `send`; `card` refuses it. Conflicts with `--grandmaster`. |
| `--priority1 <N>` | 254 | Election priority when `--grandmaster` is given. Lower wins; devices default to 128, so the default yields to any of them. |
| `--ptp-minor-version <0\|1>` | 1 | Minor version written in every PTP message sent. 1 is IEEE 1588-2019 (PTP 2.1). 0 is IEEE 1588-2008 (PTP 2.0), for older gear that refuses 2.1. Messages of either are accepted. For `ptp`, `receive` and `send`; `card` writes 2.0 and refuses 1. |
| `--clock-id <ID>` | from the network card when `--grandmaster` is given; otherwise made up for the run | This machine's PTP clock identity as eight hex bytes, for example `02-00-00-FF-FE-00-00-01`. Set it to run two such clocks on one machine. |
| `--dns-domain <DOMAIN>` | off (multicast discovery) | Find streams by asking a DNS server for the RAVENNA sessions of this domain. SAP and multicast DNS are then not used. |
| `--dns-server <ADDR[:PORT]>` | the server this machine uses | The DNS server to ask. Needs `--dns-domain`. |
| `-h`, `--help` | | Print help. |
| `-V`, `--version` | | Print the version (top level only). |

The global options mean nothing to `interfaces` and `devices`, which
read none of them.

## `paradiso interfaces`

Lists the network interfaces that can be used, one per line: name,
IPv4 address, and the link as one word: `wired`, `wifi` or `unknown`. No
other flag.

## `paradiso devices`

Lists the sound card inputs and outputs. No other flag.

## `paradiso discover`

Lists the streams announced on the network (SAP and multicast DNS, or DNS
with `--dns-domain`). Streams it cannot read are listed marked `!` with the
reason; one in an encoding this build does not read says so with the
name it was given (`left out: encoding "L32" is one this build cannot
read`). A stream outside AES67 is labelled after where it is from:
`[F32 (Paradiso only)]` for Paradiso's float, which other makers' gear
refuses, and `[L20 (not AES67)]`. `receive` and `card` say the same of
such a stream when they start on it.

| Flag | Default | Meaning |
|---|---|---|
| `--seconds <N>` | 35 | How long to listen, in seconds of real time (machine sleep counts). Devices repeat announcements about every 30 s. |

## `paradiso ptp`

Follows the PTP grandmaster and reports how well. It serves time when
allowed to (see `--grandmaster`, `--no-serve`).

| Flag | Default | Meaning |
|---|---|---|
| `--seconds <N>` | until Ctrl-C | Stop after this many seconds of real time. |

## `paradiso receive [STREAM]`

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
| `--link-offset-ms <MS>` | 10; when playing, the sound card's own measured delay plus 10 | Delay from a sample's timestamp to its playout. 0 to 2000. Raised when playing if the card cannot meet it. |
| `--play` | off | Play the stream on the default sound card output. |
| `--device <ID\|NAME>` | none | Play on this output: an id, or part of a name that fits one device (see `devices`). Implies playing. |
| `--stream-clock` | off | Time the stream from its own packets and ignore PTP. For Wi-Fi. The delay is steady but not tied to the network's clock. |
| `--hold-delay` | off | With `--stream-clock`, follow changes in the network's delay ten times more slowly. |
| `--card [NAME]` | off; `Paradiso in` if given with no name | Make a PipeWire sound card that programs can record the stream from, clocked by the stream. Linux, in builds with the `pipewire` feature. Conflicts with `--play` and `--device`. |
| `--card-cycle-ms <MS>` | 5 | With `--card`, the length of each cycle. 1 to 20. |

## `paradiso send`

Sends a stream as an announced multicast stream: a test tone by default,
or a sound card input, or what programs play to a PipeWire card.

| Flag | Default | Meaning |
|---|---|---|
| `--name <NAME>` | `Paradiso tone` | Announced stream name. |
| `--dest <ADDR>` | `239.69.x.y`, from this machine's address | Multicast group. |
| `--port <N>` | 5004 | UDP port. |
| `--channels <N>` | 2 | Number of channels. |
| `--rate <HZ>` | 48000 | One of 44100, 48000, 88200, 96000, 176400, 192000. Rates other than 48000 are tested on loopback only, not against hardware. |
| `--encoding <L16\|L24\|L20\|F32>` | L24 | Sample encoding, in either case. L20 is RFC 3190, not AES67: AES67 and ST 2110-30 receivers may refuse it. F32 is Paradiso's 32-bit float (`x.paradiso-F32`), Paradiso to Paradiso only, not AES67: other makers' gear will refuse it. F32 fits 7 channels at 48 kHz in 1 ms packets. |
| `--payload-type <PT>` | 97 for L16 and L24, 120 for L20, 122 for F32 | RTP payload type, 96 to 127. A receiver set up by hand rather than from the description matches packets by payload type alone (AES67 8.4): giving an L20 or F32 stream another type, 97 above all, takes away what keeps such a receiver from reading it as L24 or L16. |
| `--packet-time <US>` | 1000 | Packet time in microseconds: 125, 250, 333, 1000 or 4000. |
| `--tone <HZ>` | 1000 | Tone frequency. |
| `--level <DBFS>` | -20 | Tone level in dBFS. |
| `--free-run` | off | Send without a PTP master, timed by this machine's clock. |
| `--input` | off | Send the default sound card input instead of a tone. |
| `--input-device <ID\|NAME>` | none | Send this input: an id, or part of a name that fits one device. |
| `--capture-delay-ms <MS>` | 25 | How long after capture a sample is sent. Must cover the sound card's block size. |
| `--card [NAME]` | off; `Paradiso` if given with no name | Send what programs play to a PipeWire sound card clocked by the network. Linux, in builds with the `pipewire` feature. |
| `--card-cycle-ms <MS>` | 5 | With `--card`, the length of each cycle, which is also the delay added. 1 to 20. 1 leaves a program no room to wake late. |
| `--seconds <N>` | until Ctrl-C | Stop after this many seconds of real time. |

Without a PTP master the command waits up to 15 s, then stops with an
error that names `--grandmaster` and `--free-run`.

## `paradiso card`

macOS only: puts streams on the Mac sound card's inputs and sends its
outputs, with the card on the network's clock. It needs the sound card's
plug-in, which `cargo install` does not provide
([macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md)).
On other systems it stops with an error.

| Flag | Default | Meaning |
|---|---|---|
| `--file <FILE>` | none | A mapping file (TOML) of the streams and the card's size. |
| `--receive <NAME@CHANNELS>` | none | Receive a stream onto input channels, such as `NAME@1-8`. Repeatable. |
| `--send <NAME@CHANNELS>` | none | Send output channels as a stream, such as `NAME@1-2`. Repeatable. |
| `--inputs <N>` | the card as it is, grown to fit | The card's input channels. |
| `--outputs <N>` | the card as it is, grown to fit | The card's output channels. |
| `--free-run` | off | Do not wait for a PTP master: sends are timed by this Mac's clock until PTP locks, then moved to PTP and announced again. |
| `--stream-clock` | off | Time received streams from their own packets and ignore PTP. For Wi-Fi and receive-only use: with any `--send`, every receive stays silent. |
| `--hold-delay` | off | With `--stream-clock`, follow changes in the network's delay ten times more slowly. |
| `--link-offset-ms <MS>` | 10, or 250 when timed from the stream's packets | Delay from a received sample's timestamp to the card's input. At least 5: less is raised to 5, and said so. |
| `--seconds <N>` | until Ctrl-C | Stop after this long. |

## Exit codes

From `main` in `tools/paradiso-cli/src/main.rs`, and from running the
program with bad arguments:

| Code | When |
|---|---|
| 0 | The command finished: it ran to `--seconds`, or was stopped with Ctrl-C (SIGINT), or was a listing (`interfaces`, `devices`, `discover`). |
| 1 | Any error. The command prints `error: <reason>` on standard error. |
| 2 | The arguments were refused before anything ran: an unknown flag, a missing value, a value out of range, two flags that conflict. Printed by the argument parser (clap), which uses 2. |

Errors that give exit 1 include: no interface with an IPv4 address; a bad
`--clock-id` or `--dns-server`; `--dns-server` without `--dns-domain`;
`--no-serve` or `--ptp-minor-version` 1 with `card`; `receive` with no
stream, `--sdp` or `--rtsp`; a description with no audio stream this build
can read (L16, L24, L20 or F32),
or a protected one; a name that fits several streams; no PTP master within
15 s on `send` without `--free-run`; every packet failing to send; a
receive that ends because its stream stopped ("stopped receiving: ...");
and `card` on a system other than macOS.

There is no separate code for "a stream had losses": in the code read,
`receive` reports lost and late packets in its output and returns an
error only for the reasons above.

Only SIGINT is handled. SIGTERM and SIGHUP end the process the usual way
for the shell (a status above 128), without the final summary.
